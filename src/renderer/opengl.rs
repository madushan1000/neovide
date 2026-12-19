use std::cell::RefCell;
use std::convert::TryInto;
use std::env::consts::OS;
use std::env::{self};
use std::ffi::CStr;
use std::ffi::CString;
use std::ffi::c_void;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::Arc;

use gl::MAX_RENDERBUFFER_SIZE;
use gl::types::*;
use glutin::config::Config;
use glutin::config::ConfigTemplateBuilder;
use glutin::context::ContextAttributesBuilder;
use glutin::context::GlProfile;
use glutin::context::PossiblyCurrentContext;
use glutin::display::GetGlDisplay;
use glutin::prelude::*;
use glutin::surface::Surface;
use glutin::surface::SurfaceAttributesBuilder;
use glutin::surface::SwapInterval;
use glutin::surface::WindowSurface;
use glutin_winit::DisplayBuilder;
use raw_window_handle::HasWindowHandle;
use raw_window_handle::RawWindowHandle;
use skia_safe::ColorSpace;
use skia_safe::ColorType;
use skia_safe::SurfaceProps;
use skia_safe::SurfacePropsFlags;
use skia_safe::canvas::Canvas;
use skia_safe::gpu::DirectContext;
use skia_safe::gpu::FlushError;
use skia_safe::gpu::SurfaceOrigin;
use skia_safe::gpu::backend_render_targets::make_gl;
use skia_safe::gpu::gl::FramebufferInfo;
use skia_safe::gpu::surfaces::wrap_backend_render_target;
use winit::dpi::PhysicalSize;
use winit::event_loop::ActiveEventLoop;
use winit::event_loop::EventLoopProxy;
use winit::window::Window;
use winit::window::WindowAttributes;

use super::RendererSettings;
use super::SkiaRenderer;
use super::VSync;
use super::WindowConfig;
use super::WindowConfigType;
#[cfg(target_os = "macos")]
pub use super::vsync::VSyncMacosDisplayLink;
#[cfg(target_os = "windows")]
pub use super::vsync::VSyncWinDwm;
#[cfg(feature = "gpu_profiling")]
use crate::profiling::GpuCtx;
#[cfg(feature = "gpu_profiling")]
use crate::profiling::opengl::create_opengl_gpu_context;
use crate::profiling::tracy_gpu_zone;
use crate::settings::Settings;
use crate::window::EventPayload;

/// The GL context and the Skia direct context every window draws through.
///
/// A process has one GL context. Each window contributes a surface, and drawing into a
/// window means making that surface current first; the Skia side follows the same rule,
/// since a direct context belongs to the GL context it was made on.
pub struct SharedGlContext {
    context: PossiblyCurrentContext,
    gr_context: RefCell<DirectContext>,
}

thread_local! {
    /// Set by the first window; every later window draws through it.
    static SHARED_GL_CONTEXT: RefCell<Option<Rc<SharedGlContext>>> =
        const { RefCell::new(None) };
}

pub struct OpenGLSkiaRenderer {
    // NOTE: The destruction order is important, so don't re-arrange
    // If possible keep it the reverse of the initialization order
    skia_surface: skia_safe::Surface,
    fb_info: FramebufferInfo,
    shared: Rc<SharedGlContext>,
    window_surface: Surface<WindowSurface>,
    config: Config,
    window: Option<Rc<Window>>,

    settings: Arc<Settings>,
}

fn clamp_render_buffer_size(size: &PhysicalSize<u32>) -> PhysicalSize<u32> {
    PhysicalSize::new(
        size.width.clamp(1, MAX_RENDERBUFFER_SIZE),
        size.height.clamp(1, MAX_RENDERBUFFER_SIZE),
    )
}

fn get_proc_address(surface: &Surface<WindowSurface>, addr: &CStr) -> *const c_void {
    GlDisplay::get_proc_address(&surface.display(), addr)
}

impl OpenGLSkiaRenderer {
    pub fn new(window: WindowConfig, srgb: bool, vsync: bool, settings: Arc<Settings>) -> Self {
        #[allow(irrefutable_let_patterns)] // This can only be something else than OpenGL on Windows
        let config = if let WindowConfigType::OpenGL(config) = window.config {
            config
        } else {
            panic!("Not an opengl window");
        };
        let window = window.window;
        let gl_display = config.display();
        let raw_window_handle = window.window_handle().unwrap().as_raw();

        let size = clamp_render_buffer_size(&window.inner_size());

        let surface_attributes =
            SurfaceAttributesBuilder::<WindowSurface>::new().with_srgb(Some(srgb)).build(
                raw_window_handle,
                NonZeroU32::new(size.width).unwrap(),
                NonZeroU32::new(size.height).unwrap(),
            );
        let window_surface =
            unsafe { gl_display.create_window_surface(&config, &surface_attributes) }
                .expect("Failed to create Windows Surface");

        let shared =
            shared_context(&config, raw_window_handle, &window_surface, srgb, vsync, &settings);

        // NOTE: We don't care if these fails, the driver can override the SwapInterval in any case, so it needs to work in all cases
        // The OpenGL VSync is always disabled on Wayland and Windows, since they have their own
        // implementation
        let _ = if vsync && env::var("WAYLAND_DISPLAY").is_err() && OS != "windows" && OS != "macos"
        {
            window_surface
                .set_swap_interval(&shared.context, SwapInterval::Wait(NonZeroU32::new(1).unwrap()))
        } else {
            window_surface.set_swap_interval(&shared.context, SwapInterval::DontWait)
        };

        // This window's surface is what the shared context draws to from here on.
        if let Err(err) = shared.context.make_current(&window_surface) {
            log::warn!("Could not make the window's GL context current: {err}");
        }

        let fb_info = {
            let mut fboid: GLint = 0;
            unsafe { gl::GetIntegerv(gl::FRAMEBUFFER_BINDING, &mut fboid) };

            FramebufferInfo {
                fboid: fboid.try_into().expect("Could not create frame buffer id"),
                format: skia_safe::gpu::gl::Format::RGBA8.into(),
                ..Default::default()
            }
        };
        let skia_surface = create_surface(
            &config,
            &window.inner_size(),
            &shared,
            &window_surface,
            &fb_info,
            &settings,
        );

        Self {
            window_surface,
            shared,
            window: Some(window),
            config,
            fb_info,
            skia_surface,

            settings,
        }
    }
}

/// The context every window draws through, made on the first window.
fn shared_context(
    config: &Config,
    raw_window_handle: RawWindowHandle,
    window_surface: &Surface<WindowSurface>,
    srgb: bool,
    vsync: bool,
    settings: &Arc<Settings>,
) -> Rc<SharedGlContext> {
    SHARED_GL_CONTEXT.with(|cell| {
        if let Some(shared) = cell.borrow().as_ref() {
            if let Err(err) = shared.context.make_current(window_surface) {
                log::warn!("Could not make the window's GL context current: {err}");
            }
            return Rc::clone(shared);
        }

        let gl_display = config.display();
        let context_attributes = ContextAttributesBuilder::new()
            .with_profile(GlProfile::Core)
            .build(Some(raw_window_handle));
        let context = unsafe { gl_display.create_context(config, &context_attributes) }
            .expect("Failed to create OpenGL context")
            .make_current(window_surface)
            .unwrap();

        let _ = (srgb, vsync, settings);
        gl::load_with(|s| get_proc_address(window_surface, CString::new(s).unwrap().as_c_str()));

        let interface = skia_safe::gpu::gl::Interface::new_load_with(|name| {
            if name == "eglGetCurrentDisplay" {
                return std::ptr::null();
            }
            get_proc_address(window_surface, CString::new(name).unwrap().as_c_str())
        })
        .expect("Could not create interface");

        let gr_context = skia_safe::gpu::direct_contexts::make_gl(interface, None)
            .expect("Could not create direct context");

        let shared = Rc::new(SharedGlContext { context, gr_context: RefCell::new(gr_context) });
        *cell.borrow_mut() = Some(Rc::clone(&shared));
        shared
    })
}

impl SkiaRenderer for OpenGLSkiaRenderer {
    fn window(&self) -> Rc<Window> { Rc::clone(self.window.as_ref().unwrap()) }

    fn make_current(&self) {
        // Which context is current is process-wide state: the context is every window's,
        // and this binds it to this window's surface.
        if let Err(err) = self.shared.context.make_current(&self.window_surface) {
            log::warn!("Could not make the window's GL context current: {err}");
        }
    }

    fn flush(&mut self) -> Result<(), FlushError> {
        {
            tracy_gpu_zone!("skia flush");
            self.make_current();
            self.shared.gr_context.borrow_mut().flush_and_submit().map(|_| ())
        }
    }

    fn swap_buffers(&mut self) {
        {
            tracy_gpu_zone!("swap buffers");
            self.window().pre_present_notify();
            self.make_current();
            let _ = self.window_surface.swap_buffers(&self.shared.context);
        }
    }

    fn canvas(&mut self) -> &Canvas {
        self.make_current();
        self.skia_surface.canvas()
    }

    fn resize(&mut self) {
        // The new target is made against this window's surface, which has to be the one
        // the context is current on.
        self.make_current();
        self.skia_surface = create_surface(
            &self.config,
            &self.window().inner_size(),
            &self.shared,
            &self.window_surface,
            &self.fb_info,
            &self.settings,
        );
    }

    #[allow(unused_variables)]
    fn create_vsync(&self, proxy: EventLoopProxy<EventPayload>) -> VSync {
        #[cfg(target_os = "linux")]
        if env::var("WAYLAND_DISPLAY").is_ok() {
            VSync::WinitThrottling()
        } else {
            VSync::Opengl()
        }

        #[cfg(target_os = "windows")]
        {
            VSync::WindowsDwm(VSyncWinDwm::new(proxy))
        }

        #[cfg(target_os = "macos")]
        {
            VSync::MacosDisplayLink(VSyncMacosDisplayLink::new(&self.window(), proxy))
        }
    }

    #[cfg(feature = "gpu_profiling")]
    fn tracy_create_gpu_context(&self, name: &str) -> Box<dyn GpuCtx> {
        create_opengl_gpu_context(name)
    }
}

impl Drop for OpenGLSkiaRenderer {
    fn drop(&mut self) {
        // The context and the Skia direct context belong to the process, not to this
        // window: what goes here is the window's surface and its Skia target. Binding the
        // surface first means that happens on the right context, and the shared ones are
        // left for the window that is still drawing.
        self.make_current();
        self.window = None;
    }
}

fn gen_config(mut config_iterator: Box<dyn Iterator<Item = Config> + '_>) -> Config {
    config_iterator.next().unwrap()
}

fn config_template() -> ConfigTemplateBuilder {
    ConfigTemplateBuilder::new().with_stencil_size(8).with_transparency(true)
}

thread_local! {
    /// The display every window is created on.
    ///
    /// A display is one connection to the graphics stack, and a process is expected to
    /// have one. Building one per window gave the second window a second EGL state, and
    /// closing a window terminated it while the other kept drawing — which the drivers
    /// here answer with a segfault. Windows share this one instead, and it is never
    /// terminated: it lives as long as the process does.
    static SHARED_DISPLAY: RefCell<Option<glutin::display::Display>> = const { RefCell::new(None) };
}

/// A window config, taken from the shared display.
///
/// None until the first window has built one.
fn shared_config() -> Option<Config> {
    SHARED_DISPLAY.with(|cell| {
        let borrowed = cell.borrow();
        let display = borrowed.as_ref()?;
        // SAFETY: the display outlives the config, which is the window's for its whole
        // life, and asking a display for its configs does not touch window state.
        let configs = unsafe { display.find_configs(config_template().build()) }
            .expect("Failed to find a config for the shared display");
        Some(gen_config(configs))
    })
}

pub fn build_window(
    window_attributes: WindowAttributes,
    event_loop: &ActiveEventLoop,
) -> WindowConfig {
    if let Some(config) = shared_config() {
        let window = event_loop.create_window(window_attributes).expect("Could not create Window");
        return WindowConfig { window: Rc::new(window), config: WindowConfigType::OpenGL(config) };
    }

    let (window, config) = DisplayBuilder::new()
        .with_window_attributes(Some(window_attributes))
        .build(event_loop, config_template(), gen_config)
        .expect("Failed to create Window");
    let window = window.expect("Could not create Window");
    let display = config.display().clone();
    SHARED_DISPLAY.with(|cell| *cell.borrow_mut() = Some(display));
    WindowConfig { window: Rc::new(window), config: WindowConfigType::OpenGL(config) }
}

fn create_surface(
    pixel_format: &Config,
    size: &PhysicalSize<u32>,
    shared: &SharedGlContext,
    window_surface: &Surface<WindowSurface>,
    fb_info: &FramebufferInfo,
    settings: &Settings,
) -> skia_safe::Surface {
    let size = clamp_render_buffer_size(size);
    let backend_render_target = make_gl(
        size.into(),
        Some(pixel_format.num_samples().into()),
        pixel_format.stencil_size().into(),
        *fb_info,
    );

    let width = NonZeroU32::new(size.width).unwrap();
    let height = NonZeroU32::new(size.height).unwrap();
    GlSurface::resize(window_surface, &shared.context, width, height);

    let render_settings = settings.get::<RendererSettings>();

    let surface_props = SurfaceProps::new_with_text_properties(
        SurfacePropsFlags::default(),
        render_settings.pixel_geometry.into(),
        render_settings.text_contrast,
        render_settings.text_gamma,
    );

    // NOTE: It would be much better to render using a linear gamma format, and SRGB backbuffer
    // format But currently the Skia glyph atlas uses a 32-bit linear format texture, so some color
    // precision is lost, and the font colors will be slightly off.
    wrap_backend_render_target(
        &mut shared.gr_context.borrow_mut(),
        &backend_render_target,
        SurfaceOrigin::BottomLeft,
        ColorType::RGBA8888,
        ColorSpace::new_srgb(),
        Some(surface_props).as_ref(),
    )
    .expect("Could not create skia backend render target")
}
