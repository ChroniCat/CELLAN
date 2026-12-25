#![allow(clippy::missing_errors_doc)]
#![allow(clippy::undocumented_unsafe_blocks)]

use crate::capture::{capture_channel, CaptureReceiver, CaptureSender, CaptureState};
use crate::{renderer, RenderState, SurfaceErrorAction, WgpuConfiguration};
use egui::{Context, Event, UserData, ViewportId, ViewportIdMap, ViewportIdSet};
use std::{
    future::Future,
    num::NonZeroU32,
    sync::Arc,
    task::{Context as TaskContext, Poll, RawWaker, RawWakerVTable, Waker},
};

struct SurfaceState {
    surface: wgpu::Surface<'static>,
    alpha_mode: wgpu::CompositeAlphaMode,
    width: u32,
    height: u32,
    configured: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurfaceRecoveryMode {
    /// Reconfigure the existing swapchain in-place (synced to the live window size).
    Reconfigure,
    /// Drop the dead `wgpu::Surface` (`VkSurfaceKHR` / DXGI surface) and create a fresh one
    /// from the retained `winit::window::Window`.
    RecreateFromWindow,
}

fn choose_surface_recovery_mode(
    err: &wgpu::SurfaceError,
    consecutive_errors: u32,
) -> SurfaceRecoveryMode {
    match err {
        wgpu::SurfaceError::Lost | wgpu::SurfaceError::Other => {
            SurfaceRecoveryMode::RecreateFromWindow
        }
        wgpu::SurfaceError::Outdated | wgpu::SurfaceError::Timeout => {
            if consecutive_errors >= 2 {
                SurfaceRecoveryMode::RecreateFromWindow
            } else {
                SurfaceRecoveryMode::Reconfigure
            }
        }
        wgpu::SurfaceError::OutOfMemory => SurfaceRecoveryMode::Reconfigure,
    }
}

fn poll_ready_once<F: Future>(fut: F) -> Option<F::Output> {
    fn noop_clone(_: *const ()) -> RawWaker {
        RawWaker::new(std::ptr::null(), &VTABLE)
    }
    fn noop(_: *const ()) {}
    static VTABLE: RawWakerVTable = RawWakerVTable::new(noop_clone, noop, noop, noop);
    let waker = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
    let mut cx = TaskContext::from_waker(&waker);
    let mut fut = std::pin::pin!(fut);
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(out) => Some(out),
        Poll::Pending => None,
    }
}

/// Everything you need to paint egui with [`wgpu`] on [`winit`].
///
/// Alternatively you can use [`crate::Renderer`] directly.
///
/// NOTE: all egui viewports share the same painter.
pub struct Painter {
    context: Context,
    configuration: WgpuConfiguration,
    msaa_samples: u32,
    support_transparent_backbuffer: bool,
    dithering: bool,
    depth_format: Option<wgpu::TextureFormat>,
    screen_capture_state: Option<CaptureState>,

    instance: wgpu::Instance,
    render_state: Option<RenderState>,

    // Per viewport/window:
    depth_texture_view: ViewportIdMap<wgpu::TextureView>,
    msaa_texture_view: ViewportIdMap<wgpu::TextureView>,
    surfaces: ViewportIdMap<SurfaceState>,
    windows: ViewportIdMap<Arc<winit::window::Window>>,
    surface_error_streak: ViewportIdMap<u32>,
    capture_tx: CaptureSender,
    capture_rx: CaptureReceiver,
}

impl Painter {
    /// Manages [`wgpu`] state, including surface state, required to render egui.
    ///
    /// Only the [`wgpu::Instance`] is initialized here. Device selection and the initialization
    /// of render + surface state is deferred until the painter is given its first window target
    /// via [`set_window()`](Self::set_window). (Ensuring that a device that's compatible with the
    /// native window is chosen)
    ///
    /// Before calling [`paint_and_update_textures()`](Self::paint_and_update_textures) a
    /// [`wgpu::Surface`] must be initialized (and corresponding render state) by calling
    /// [`set_window()`](Self::set_window) once you have
    /// a [`winit::window::Window`] with a valid `.raw_window_handle()`
    /// associated.
    pub async fn new(
        context: Context,
        configuration: WgpuConfiguration,
        msaa_samples: u32,
        depth_format: Option<wgpu::TextureFormat>,
        support_transparent_backbuffer: bool,
        dithering: bool,
    ) -> Self {
        let (capture_tx, capture_rx) = capture_channel();
        let instance = configuration.wgpu_setup.new_instance().await;

        Self {
            context,
            configuration,
            msaa_samples,
            support_transparent_backbuffer,
            dithering,
            depth_format,
            screen_capture_state: None,

            instance,
            render_state: None,

            depth_texture_view: Default::default(),
            surfaces: Default::default(),
            windows: Default::default(),
            surface_error_streak: Default::default(),
            msaa_texture_view: Default::default(),

            capture_tx,
            capture_rx,
        }
    }

    /// Get the [`RenderState`].
    ///
    /// Will return [`None`] if the render state has not been initialized yet.
    pub fn render_state(&self) -> Option<RenderState> {
        self.render_state.clone()
    }

    fn select_alpha_mode(
        support_transparent_backbuffer: bool,
        surface: &wgpu::Surface<'_>,
        adapter: &wgpu::Adapter,
    ) -> wgpu::CompositeAlphaMode {
        if support_transparent_backbuffer {
            let supported_alpha_modes = surface.get_capabilities(adapter).alpha_modes;

            // Prefer pre multiplied over post multiplied!
            if supported_alpha_modes.contains(&wgpu::CompositeAlphaMode::PreMultiplied) {
                wgpu::CompositeAlphaMode::PreMultiplied
            } else if supported_alpha_modes.contains(&wgpu::CompositeAlphaMode::PostMultiplied) {
                wgpu::CompositeAlphaMode::PostMultiplied
            } else {
                log::warn!("Transparent window was requested, but the active wgpu surface does not support a `CompositeAlphaMode` with transparency.");
                wgpu::CompositeAlphaMode::Auto
            }
        } else {
            wgpu::CompositeAlphaMode::Auto
        }
    }

    fn configure_surface(
        surface_state: &SurfaceState,
        render_state: &RenderState,
        config: &WgpuConfiguration,
    ) -> bool {
        profiling::function_scope!();

        let width = surface_state.width;
        let height = surface_state.height;
        if width == 0 || height == 0 {
            return false;
        }

        let Some(default_config) = surface_state
            .surface
            .get_default_config(&render_state.adapter, width, height)
        else {
            log::warn!("Surface is not currently supported by adapter ({width}x{height})");
            return false;
        };

        let mut surf_config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: render_state.target_format,
            present_mode: config.present_mode,
            alpha_mode: surface_state.alpha_mode,
            view_formats: vec![render_state.target_format],
            ..default_config
        };

        if let Some(desired_maximum_frame_latency) = config.desired_maximum_frame_latency {
            surf_config.desired_maximum_frame_latency = desired_maximum_frame_latency;
        }

        // Guard `Surface::configure` with wgpu error scopes so a transient display-wake
        // failure (e.g. VK_ERROR_SURFACE_LOST_KHR / InvalidSurface while a monitor is
        // still waking up) logs and returns `false` instead of panicking the app.
        render_state
            .device
            .push_error_scope(wgpu::ErrorFilter::Validation);
        render_state
            .device
            .push_error_scope(wgpu::ErrorFilter::Internal);
        render_state
            .device
            .push_error_scope(wgpu::ErrorFilter::OutOfMemory);

        surface_state
            .surface
            .configure(&render_state.device, &surf_config);

        let oom = poll_ready_once(render_state.device.pop_error_scope()).flatten();
        let internal = poll_ready_once(render_state.device.pop_error_scope()).flatten();
        let validation = poll_ready_once(render_state.device.pop_error_scope()).flatten();
        if let Some(err) = oom.or(internal).or(validation) {
            log::warn!("Surface::configure failed ({width}x{height}): {err}");
            return false;
        }
        true
    }

    /// Updates (or clears) the [`winit::window::Window`] associated with the [`Painter`]
    ///
    /// This creates a [`wgpu::Surface`] for the given Window (as well as initializing render
    /// state if needed) that is used for egui rendering.
    ///
    /// This must be called before trying to render via
    /// [`paint_and_update_textures`](Self::paint_and_update_textures)
    ///
    /// # Portability
    ///
    /// _In particular it's important to note that on Android a it's only possible to create
    /// a window surface between `Resumed` and `Paused` lifecycle events, and Winit will panic on
    /// attempts to query the raw window handle while paused._
    ///
    /// On Android [`set_window`](Self::set_window) should be called with `Some(window)` for each
    /// `Resumed` event and `None` for each `Paused` event. Currently, on all other platforms
    /// [`set_window`](Self::set_window) may be called with `Some(window)` as soon as you have a
    /// valid [`winit::window::Window`].
    ///
    /// # Errors
    /// If the provided wgpu configuration does not match an available device.
    pub async fn set_window(
        &mut self,
        viewport_id: ViewportId,
        window: Option<Arc<winit::window::Window>>,
    ) -> Result<(), crate::WgpuError> {
        profiling::scope!("Painter::set_window"); // profile_function gives bad names for async functions

        if let Some(window) = window {
            self.windows.insert(viewport_id, Arc::clone(&window));
            let size = window.inner_size();
            if !self.surfaces.contains_key(&viewport_id) {
                match self.instance.create_surface(window) {
                    Ok(surface) => self.add_surface(surface, viewport_id, size).await?,
                    Err(err) if self.render_state.is_some() => {
                        log::warn!("Transient create_surface failure during recovery: {err}");
                    }
                    Err(err) => return Err(err.into()),
                }
            }
        } else {
            log::warn!("No window - clearing all surfaces");
            self.surfaces.clear();
            self.windows.clear();
            self.surface_error_streak.clear();
        }
        Ok(())
    }

    /// Updates (or clears) the [`winit::window::Window`] associated with the [`Painter`] without taking ownership of the window.
    ///
    /// Like [`set_window`](Self::set_window) except:
    ///
    /// # Safety
    /// The user is responsible for ensuring that the window is alive for as long as it is set.
    pub async unsafe fn set_window_unsafe(
        &mut self,
        viewport_id: ViewportId,
        window: Option<&winit::window::Window>,
    ) -> Result<(), crate::WgpuError> {
        profiling::scope!("Painter::set_window_unsafe"); // profile_function gives bad names for async functions

        if let Some(window) = window {
            let size = window.inner_size();
            if !self.surfaces.contains_key(&viewport_id) {
                let surface = unsafe {
                    self.instance
                        .create_surface_unsafe(wgpu::SurfaceTargetUnsafe::from_window(&window)?)?
                };
                self.add_surface(surface, viewport_id, size).await?;
            }
        } else {
            log::warn!("No window - clearing all surfaces");
            self.surfaces.clear();
            self.windows.clear();
            self.surface_error_streak.clear();
        }
        Ok(())
    }

    async fn add_surface(
        &mut self,
        surface: wgpu::Surface<'static>,
        viewport_id: ViewportId,
        size: winit::dpi::PhysicalSize<u32>,
    ) -> Result<(), crate::WgpuError> {
        let render_state = if let Some(render_state) = &self.render_state {
            render_state
        } else {
            let render_state = RenderState::create(
                &self.configuration,
                &self.instance,
                Some(&surface),
                self.depth_format,
                self.msaa_samples,
                self.dithering,
            )
            .await?;
            self.render_state.get_or_insert(render_state)
        };
        let alpha_mode = Self::select_alpha_mode(
            self.support_transparent_backbuffer,
            &surface,
            &render_state.adapter,
        );
        self.surfaces.insert(
            viewport_id,
            SurfaceState {
                surface,
                width: size.width,
                height: size.height,
                alpha_mode,
                configured: false,
            },
        );
        let Some(width) = NonZeroU32::new(size.width) else {
            log::debug!("The window width was zero; skipping generate textures");
            return Ok(());
        };
        let Some(height) = NonZeroU32::new(size.height) else {
            log::debug!("The window height was zero; skipping generate textures");
            return Ok(());
        };
        let _ = self.resize_and_generate_depth_texture_view_and_msaa_view(viewport_id, width, height);
        Ok(())
    }

    /// Returns the maximum texture dimension supported if known
    ///
    /// This API will only return a known dimension after `set_window()` has been called
    /// at least once, since the underlying device and render state are initialized lazily
    /// once we have a window (that may determine the choice of adapter/device).
    pub fn max_texture_side(&self) -> Option<usize> {
        self.render_state
            .as_ref()
            .map(|rs| rs.device.limits().max_texture_dimension_2d as usize)
    }

    fn resize_and_generate_depth_texture_view_and_msaa_view(
        &mut self,
        viewport_id: ViewportId,
        width_in_pixels: NonZeroU32,
        height_in_pixels: NonZeroU32,
    ) -> bool {
        profiling::function_scope!();

        let width = width_in_pixels.get();
        let height = height_in_pixels.get();

        let render_state = self.render_state.as_ref().unwrap();
        let surface_state = self.surfaces.get_mut(&viewport_id).unwrap();

        surface_state.width = width;
        surface_state.height = height;

        let configured = Self::configure_surface(surface_state, render_state, &self.configuration);
        surface_state.configured = configured;

        if let Some(depth_format) = self.depth_format {
            self.depth_texture_view.insert(
                viewport_id,
                render_state
                    .device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some("egui_depth_texture"),
                        size: wgpu::Extent3d {
                            width,
                            height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: self.msaa_samples,
                        dimension: wgpu::TextureDimension::D2,
                        format: depth_format,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[depth_format],
                    })
                    .create_view(&wgpu::TextureViewDescriptor::default()),
            );
        }

        if let Some(render_state) = (self.msaa_samples > 1)
            .then_some(self.render_state.as_ref())
            .flatten()
        {
            let texture_format = render_state.target_format;
            self.msaa_texture_view.insert(
                viewport_id,
                render_state
                    .device
                    .create_texture(&wgpu::TextureDescriptor {
                        label: Some("egui_msaa_texture"),
                        size: wgpu::Extent3d {
                            width,
                            height,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: self.msaa_samples,
                        dimension: wgpu::TextureDimension::D2,
                        format: texture_format,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[texture_format],
                    })
                    .create_view(&wgpu::TextureViewDescriptor::default()),
            );
        };
        configured
    }

    fn flush_textures_without_present(
        render_state: &RenderState,
        textures_delta: &epaint::textures::TexturesDelta,
    ) {
        let mut renderer = render_state.renderer.write();
        for (id, image_delta) in &textures_delta.set {
            renderer.update_texture(
                &render_state.device,
                &render_state.queue,
                *id,
                image_delta,
            );
        }
        for id in &textures_delta.free {
            renderer.free_texture(id);
        }
    }

    fn live_viewport_size(&self, viewport_id: ViewportId) -> Option<(u32, u32)> {
        if let Some(window) = self.windows.get(&viewport_id) {
            let size = window.inner_size();
            Some((size.width, size.height))
        } else {
            self.surfaces
                .get(&viewport_id)
                .map(|s| (s.width, s.height))
        }
    }

    fn reconfigure_for_live_size(&mut self, viewport_id: ViewportId) -> bool {
        let Some((live_w, live_h)) = self.live_viewport_size(viewport_id) else {
            return false;
        };
        let (Some(w), Some(h)) = (NonZeroU32::new(live_w), NonZeroU32::new(live_h)) else {
            return false;
        };
        let needs_resize = {
            let Some(surface_state) = self.surfaces.get(&viewport_id) else {
                return false;
            };
            surface_state.width != live_w || surface_state.height != live_h
        };
        if needs_resize {
            self.resize_and_generate_depth_texture_view_and_msaa_view(viewport_id, w, h)
        } else if let (Some(surface_state), Some(render_state)) = (
            self.surfaces.get_mut(&viewport_id),
            self.render_state.as_ref(),
        ) {
            let configured =
                Self::configure_surface(surface_state, render_state, &self.configuration);
            surface_state.configured = configured;
            configured
        } else {
            false
        }
    }

    fn recreate_surface_from_window(&mut self, viewport_id: ViewportId) -> bool {
        let Some(window) = self.windows.get(&viewport_id).cloned() else {
            return self.reconfigure_for_live_size(viewport_id);
        };
        let size = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return false;
        };
        if let Some(render_state) = self.render_state.as_ref() {
            render_state.device.poll(wgpu::Maintain::Wait);
        }
        // Drop the old wgpu::Surface BEFORE calling `create_surface` so DXGI / Vulkan never
        // reject the HWND with `ERROR_NATIVE_WINDOW_IN_USE_KHR` / "window is in use".
        self.surfaces.remove(&viewport_id);
        let surface = match self.instance.create_surface(window) {
            Ok(surface) => surface,
            Err(err) => {
                log::warn!("Failed to recreate wgpu surface after display wake/loss: {err}");
                return false;
            }
        };
        let Some(render_state) = self.render_state.as_ref() else {
            return false;
        };
        let alpha_mode = Self::select_alpha_mode(
            self.support_transparent_backbuffer,
            &surface,
            &render_state.adapter,
        );
        self.surfaces.insert(
            viewport_id,
            SurfaceState {
                surface,
                alpha_mode,
                width: size.width,
                height: size.height,
                configured: false,
            },
        );
        self.resize_and_generate_depth_texture_view_and_msaa_view(viewport_id, w, h)
    }

    fn recover_viewport_surface(&mut self, viewport_id: ViewportId, err: &wgpu::SurfaceError) {
        let streak = self.surface_error_streak.entry(viewport_id).or_insert(0);
        *streak = streak.saturating_add(1);
        let consecutive = *streak;

        if matches!(self.live_viewport_size(viewport_id), Some((0, _) | (_, 0))) {
            return;
        }
        if !self.surfaces.contains_key(&viewport_id) {
            let _ = self.recreate_surface_from_window(viewport_id);
            return;
        }
        match choose_surface_recovery_mode(err, consecutive) {
            SurfaceRecoveryMode::Reconfigure => {
                if !self.reconfigure_for_live_size(viewport_id) {
                    let _ = self.recreate_surface_from_window(viewport_id);
                }
            }
            SurfaceRecoveryMode::RecreateFromWindow => {
                let _ = self.recreate_surface_from_window(viewport_id);
            }
        }
    }

    pub fn on_window_resized(
        &mut self,
        viewport_id: ViewportId,
        width_in_pixels: NonZeroU32,
        height_in_pixels: NonZeroU32,
    ) {
        profiling::function_scope!();

        if self.surfaces.contains_key(&viewport_id) {
            if !self.resize_and_generate_depth_texture_view_and_msaa_view(
                viewport_id,
                width_in_pixels,
                height_in_pixels,
            ) {
                let _ = self.recreate_surface_from_window(viewport_id);
            }
        } else if self.windows.contains_key(&viewport_id) {
            let _ = self.recreate_surface_from_window(viewport_id);
        } else {
            log::warn!("Ignoring window resize notification with no surface created via Painter::set_window()");
        }
    }

    /// Returns two things:
    ///
    /// The approximate number of seconds spent on vsync-waiting (if any),
    /// and the captures captured screenshot if it was requested.
    ///
    /// If `capture_data` isn't empty, a screenshot will be captured.
    pub fn paint_and_update_textures(
        &mut self,
        viewport_id: ViewportId,
        pixels_per_point: f32,
        clear_color: [f32; 4],
        clipped_primitives: &[epaint::ClippedPrimitive],
        textures_delta: &epaint::textures::TexturesDelta,
        capture_data: Vec<UserData>,
    ) -> f32 {
        profiling::function_scope!();

        let capture = !capture_data.is_empty();
        let mut vsync_sec = 0.0;

        if self.render_state.is_none() {
            return vsync_sec;
        }

        if !self.surfaces.contains_key(&viewport_id) {
            if self.windows.contains_key(&viewport_id) {
                Self::flush_textures_without_present(
                    self.render_state.as_ref().unwrap(),
                    textures_delta,
                );
                let err = wgpu::SurfaceError::Lost;
                if matches!(
                    (*self.configuration.on_surface_error)(err.clone()),
                    SurfaceErrorAction::RecreateSurface
                ) {
                    self.recover_viewport_surface(viewport_id, &err);
                }
            }
            return vsync_sec;
        }

        // Guard against minimized / 0x0 surfaces (never call `get_current_texture` on an
        // unconfigured 0x0 surface; if the window just restored to non-zero, sync it first).
        if let Some((live_w, live_h)) = self.live_viewport_size(viewport_id) {
            if live_w == 0 || live_h == 0 {
                Self::flush_textures_without_present(
                    self.render_state.as_ref().unwrap(),
                    textures_delta,
                );
                let _ = (*self.configuration.on_surface_error)(wgpu::SurfaceError::Outdated);
                return vsync_sec;
            }
            let cur = self.surfaces.get(&viewport_id).unwrap();
            if cur.width == 0 || cur.height == 0 {
                if !self.reconfigure_for_live_size(viewport_id) {
                    let _ = self.recreate_surface_from_window(viewport_id);
                }
            }
        }

        let unconfigured_or_empty = match self.surfaces.get(&viewport_id) {
            Some(s) => s.width == 0 || s.height == 0 || !s.configured,
            None => true,
        };
        if unconfigured_or_empty {
            Self::flush_textures_without_present(
                self.render_state.as_ref().unwrap(),
                textures_delta,
            );
            let err = wgpu::SurfaceError::Other;
            if matches!(
                (*self.configuration.on_surface_error)(err.clone()),
                SurfaceErrorAction::RecreateSurface
            ) {
                self.recover_viewport_surface(viewport_id, &err);
            }
            return vsync_sec;
        }

        let Some(render_state) = self.render_state.as_mut() else {
            return vsync_sec;
        };
        let Some(surface_state) = self.surfaces.get(&viewport_id) else {
            return vsync_sec;
        };

        let mut encoder =
            render_state
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("encoder"),
                });

        // Upload all resources for the GPU.
        let screen_descriptor = renderer::ScreenDescriptor {
            size_in_pixels: [surface_state.width, surface_state.height],
            pixels_per_point,
        };

        let user_cmd_bufs = {
            let mut renderer = render_state.renderer.write();
            for (id, image_delta) in &textures_delta.set {
                renderer.update_texture(
                    &render_state.device,
                    &render_state.queue,
                    *id,
                    image_delta,
                );
            }

            renderer.update_buffers(
                &render_state.device,
                &render_state.queue,
                &mut encoder,
                clipped_primitives,
                &screen_descriptor,
            )
        };

        let output_frame = {
            profiling::scope!("get_current_texture");
            // This is what vsync-waiting happens on my Mac.
            let start = web_time::Instant::now();
            let output_frame = surface_state.surface.get_current_texture();
            vsync_sec += start.elapsed().as_secs_f32();
            output_frame
        };

        let output_frame = match output_frame {
            Ok(frame) => frame,
            Err(err) => {
                {
                    let mut renderer = render_state.renderer.write();
                    for id in &textures_delta.free {
                        renderer.free_texture(id);
                    }
                }
                match (*self.configuration.on_surface_error)(err.clone()) {
                    SurfaceErrorAction::RecreateSurface => {
                        self.recover_viewport_surface(viewport_id, &err);
                    }
                    SurfaceErrorAction::SkipFrame => {}
                }
                return vsync_sec;
            }
        };
        let suboptimal = output_frame.suboptimal;

        let mut capture_buffer = None;
        {
            let renderer = render_state.renderer.read();

            let target_texture = if capture {
                let capture_state = self.screen_capture_state.get_or_insert_with(|| {
                    CaptureState::new(&render_state.device, &output_frame.texture)
                });
                capture_state.update(&render_state.device, &output_frame.texture);

                &capture_state.texture
            } else {
                &output_frame.texture
            };
            let target_view = target_texture.create_view(&wgpu::TextureViewDescriptor::default());

            let (view, resolve_target) = (self.msaa_samples > 1)
                .then_some(self.msaa_texture_view.get(&viewport_id))
                .flatten()
                .map_or((&target_view, None), |texture_view| {
                    (texture_view, Some(&target_view))
                });

            let render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("egui_render"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    resolve_target,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: clear_color[0] as f64,
                            g: clear_color[1] as f64,
                            b: clear_color[2] as f64,
                            a: clear_color[3] as f64,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: self.depth_texture_view.get(&viewport_id).map(|view| {
                    wgpu::RenderPassDepthStencilAttachment {
                        view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            // It is very unlikely that the depth buffer is needed after egui finished rendering
                            // so no need to store it. (this can improve performance on tiling GPUs like mobile chips or Apple Silicon)
                            store: wgpu::StoreOp::Discard,
                        }),
                        stencil_ops: None,
                    }
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });

            // Forgetting the pass' lifetime means that we are no longer compile-time protected from
            // runtime errors caused by accessing the parent encoder before the render pass is dropped.
            // Since we don't pass it on to the renderer, we should be perfectly safe against this mistake here!
            renderer.render(
                &mut render_pass.forget_lifetime(),
                clipped_primitives,
                &screen_descriptor,
            );

            if capture {
                if let Some(capture_state) = &mut self.screen_capture_state {
                    capture_buffer = Some(capture_state.copy_textures(
                        &render_state.device,
                        &output_frame,
                        &mut encoder,
                    ));
                }
            }
        }

        let encoded = {
            profiling::scope!("CommandEncoder::finish");
            encoder.finish()
        };

        // Submit the commands: both the main buffer and user-defined ones.
        {
            profiling::scope!("Queue::submit");
            // wgpu doesn't document where vsync can happen. Maybe here?
            let start = web_time::Instant::now();
            render_state
                .queue
                .submit(user_cmd_bufs.into_iter().chain([encoded]));
            vsync_sec += start.elapsed().as_secs_f32();
        };

        // Free textures marked for destruction **after** queue submit since they might still be used in the current frame.
        // Calling `wgpu::Texture::destroy` on a texture that is still in use would invalidate the command buffer(s) it is used in.
        // However, once we called `wgpu::Queue::submit`, it is up for wgpu to determine how long the underlying gpu resource has to live.
        {
            let mut renderer = render_state.renderer.write();
            for id in &textures_delta.free {
                renderer.free_texture(id);
            }
        }

        if let Some(capture_buffer) = capture_buffer {
            if let Some(screen_capture_state) = &mut self.screen_capture_state {
                screen_capture_state.read_screen_rgba(
                    self.context.clone(),
                    capture_buffer,
                    capture_data,
                    self.capture_tx.clone(),
                    viewport_id,
                );
            }
        }

        {
            profiling::scope!("present");
            // wgpu doesn't document where vsync can happen. Maybe here?
            let start = web_time::Instant::now();
            output_frame.present();
            vsync_sec += start.elapsed().as_secs_f32();
        }

        self.surface_error_streak.remove(&viewport_id);
        if let Some(cb) = &self.configuration.on_surface_present {
            cb();
        }
        if suboptimal && !self.reconfigure_for_live_size(viewport_id) {
            let _ = self.recreate_surface_from_window(viewport_id);
        }

        vsync_sec
    }

    /// Call this at the beginning of each frame to receive the requested screenshots.
    pub fn handle_screenshots(&self, events: &mut Vec<Event>) {
        for (viewport_id, user_data, screenshot) in self.capture_rx.try_iter() {
            let screenshot = Arc::new(screenshot);
            for data in user_data {
                events.push(Event::Screenshot {
                    viewport_id,
                    user_data: data,
                    image: screenshot.clone(),
                });
            }
        }
    }

    pub fn gc_viewports(&mut self, active_viewports: &ViewportIdSet) {
        self.surfaces.retain(|id, _| active_viewports.contains(id));
        self.windows.retain(|id, _| active_viewports.contains(id));
        self.surface_error_streak
            .retain(|id, _| active_viewports.contains(id));
        self.depth_texture_view
            .retain(|id, _| active_viewports.contains(id));
        self.msaa_texture_view
            .retain(|id, _| active_viewports.contains(id));
    }

    #[allow(clippy::needless_pass_by_ref_mut, clippy::unused_self)]
    pub fn destroy(&mut self) {
        // TODO(emilk): something here?
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn surface_recovery_mode_recreates_dead_surfaces_and_escalates_persistent_stalls() {
        assert_eq!(
            choose_surface_recovery_mode(&wgpu::SurfaceError::Lost, 1),
            SurfaceRecoveryMode::RecreateFromWindow
        );
        assert_eq!(
            choose_surface_recovery_mode(&wgpu::SurfaceError::Other, 1),
            SurfaceRecoveryMode::RecreateFromWindow
        );
        assert_eq!(
            choose_surface_recovery_mode(&wgpu::SurfaceError::Outdated, 1),
            SurfaceRecoveryMode::Reconfigure
        );
        assert_eq!(
            choose_surface_recovery_mode(&wgpu::SurfaceError::Outdated, 2),
            SurfaceRecoveryMode::RecreateFromWindow
        );
        assert_eq!(
            choose_surface_recovery_mode(&wgpu::SurfaceError::Timeout, 1),
            SurfaceRecoveryMode::Reconfigure
        );
        assert_eq!(
            choose_surface_recovery_mode(&wgpu::SurfaceError::Timeout, 2),
            SurfaceRecoveryMode::RecreateFromWindow
        );
        assert_eq!(
            choose_surface_recovery_mode(&wgpu::SurfaceError::OutOfMemory, 3),
            SurfaceRecoveryMode::Reconfigure
        );
    }

    #[test]
    fn poll_ready_once_extracts_immediate_future_result() {
        assert_eq!(
            poll_ready_once(std::future::ready(Some(42u32))),
            Some(Some(42u32))
        );
        assert_eq!(poll_ready_once(std::future::pending::<u32>()), None);
    }
}
