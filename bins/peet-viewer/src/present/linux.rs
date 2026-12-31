//! Presentation through a Wayland subsurface.
//!
//! The subsurface belongs to the GPUI window's surface and sits below it. It has an event queue
//! and an EGL context of its own, so the decode thread draws and commits without waiting for
//! the UI. Pictures come in system memory, as 4:2:0 planes; the GPU converts and scales them.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use glow::HasContext as _;
use khronos_egl as egl;
use peet_codec::linux::{DecodedFrame, FfmpegDecoder};
use peet_codec::CodecError;
use peet_proto::SourceId;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_compositor::WlCompositor, wl_region::WlRegion, wl_registry::WlRegistry,
    wl_subcompositor::WlSubcompositor, wl_subsurface::WlSubsurface, wl_surface::WlSurface,
};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::viewporter::client::{
    wp_viewport::WpViewport, wp_viewporter::WpViewporter,
};

use super::{layout, tiles, Edges, Placement, SharedPlacement, SharedTiles, View};

/// The GPUI window: its `wl_display` and `wl_surface` pointers, as numbers so that threads can
/// pass them around. Valid until the window closes; whoever uses them holds a [`Pass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeWindow {
    pub display: usize,
    pub surface: usize,
}

pub type Decoder = FfmpegDecoder;

/// Sends what is queued. When the compositor is too busy to take it all, the rest goes with the
/// next flush: the window makes one for every frame.
fn flush(connection: &Connection) -> Result<()> {
    match connection.flush() {
        Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(()),
        done => Ok(done?),
    }
}

/// Whether the window is closing, and how many surfaces are attached to it.
static WINDOW: (Mutex<(bool, usize)>, Condvar) = (Mutex::new((false, 0)), Condvar::new());

/// Permission to use the window's pointers. [`close_window`] waits until all are given back.
struct Pass;

impl Pass {
    fn take() -> Result<Self> {
        let mut window = WINDOW.0.lock().expect("window poisoned");
        anyhow::ensure!(!window.0, "the window is closing");
        window.1 += 1;
        Ok(Self)
    }
}

impl Drop for Pass {
    fn drop(&mut self) {
        if let Ok(mut window) = WINDOW.0.lock() {
            window.1 -= 1;
        }
        WINDOW.1.notify_all();
    }
}

/// Call before the window goes away, after telling its session to quit. Returns whether nothing
/// uses the window any more; if false, `patience` ran out and it must not be destroyed.
pub fn close_window(patience: Duration) -> bool {
    let mut window = WINDOW.0.lock().expect("window poisoned");
    window.0 = true;
    let (window, _) = WINDOW
        .1
        .wait_timeout_while(window, patience, |w| w.1 > 0)
        .expect("window poisoned");
    window.1 == 0
}

/// The video processor on a GPU can turn out unable to take a stream only once it sees it.
/// After this many failures decoding moves to the CPU.
const GPU_FAILURES: u32 = 3;

struct Events;

impl Dispatch<WlRegistry, GlobalListContents> for Events {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
delegate_noop!(Events: WlCompositor);
delegate_noop!(Events: WlSubcompositor);
delegate_noop!(Events: WlSubsurface);
delegate_noop!(Events: WlRegion);
delegate_noop!(Events: WpViewporter);
delegate_noop!(Events: WpViewport);
delegate_noop!(Events: ignore WlSurface);

type Egl = egl::Instance<egl::Static>;

/// The surface and everything that draws on it. Fields drop in order, but EGL and GL objects
/// are released by hand first.
struct Canvas {
    egl: Egl,
    display: egl::Display,
    context: egl::Context,
    drawable: egl::Surface,
    window: wayland_egl::WlEglSurface,
    gl: glow::Context,
    viewport: WpViewport,
    subsurface: WlSubsurface,
    surface: WlSurface,
    queue: EventQueue<Events>,
    connection: Connection,
    /// Last, so that everything above is gone when it is given back.
    _pass: Pass,
}

impl Canvas {
    fn new(window: NativeWindow) -> Result<Self> {
        let pass = Pass::take()?;
        let (display, parent) = (window.display as *mut c_void, window.surface as *mut c_void);
        // SAFETY: the pointers come from GPUI's live window (see `NativeWindow`).
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let connection = Connection::from_backend(backend);
        // SAFETY: as above; the pointer is a wl_surface.
        let parent = unsafe { ObjectId::from_ptr(WlSurface::interface(), parent.cast()) }
            .context("the window's surface")?;
        let parent = WlSurface::from_id(&connection, parent).context("the window's surface")?;

        let (globals, queue) = registry_queue_init::<Events>(&connection)?;
        let qh = queue.handle();
        let compositor: WlCompositor = globals.bind(&qh, 1..=4, ())?;
        let subcompositor: WlSubcompositor = globals.bind(&qh, 1..=1, ())?;
        let viewporter: WpViewporter = globals
            .bind(&qh, 1..=1, ())
            .context("the compositor cannot scale surfaces")?;
        let surface = compositor.create_surface(&qh, ());
        // The pointer goes to the GPUI window above.
        let nowhere = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&nowhere));
        nowhere.destroy();
        let subsurface = subcompositor.get_subsurface(&surface, &parent, &qh, ());
        subsurface.place_below(&parent);
        // Pictures appear as they are committed rather than with the parent's next frame.
        subsurface.set_desync();
        let viewport = viewporter.get_viewport(&surface, &qh, ());
        flush(&connection)?;

        let egl = Egl::new(egl::Static);
        // SAFETY: a live wl_display, which EGL recognises as such.
        let egl_display = unsafe { egl.get_display(display) }.context("no EGL display")?;
        egl.initialize(egl_display)?;
        egl.bind_api(egl::OPENGL_ES_API)?;
        #[rustfmt::skip]
        let wanted = [
            egl::SURFACE_TYPE, egl::WINDOW_BIT,
            egl::RENDERABLE_TYPE, egl::OPENGL_ES3_BIT,
            egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8,
            egl::NONE,
        ];
        let config = egl
            .choose_first_config(egl_display, &wanted)?
            .context("no suitable EGL configuration")?;
        let version = [egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE];
        let context = egl.create_context(egl_display, config, None, &version)?;
        let window = wayland_egl::WlEglSurface::new(surface.id(), 16, 16)?;
        // SAFETY: a live wl_egl_window, which outlives the EGL surface.
        let drawable = unsafe {
            egl.create_window_surface(egl_display, config, window.ptr().cast_mut(), None)
        }?;
        egl.make_current(egl_display, Some(drawable), Some(drawable), Some(context))?;
        // Never wait for the compositor to show a picture: it shows none while the window is
        // hidden, and Wayland does not tear.
        egl.swap_interval(egl_display, 0)?;
        // SAFETY: the context is current, so its functions resolve.
        let gl = unsafe {
            glow::Context::from_loader_function(|name| {
                egl.get_proc_address(name)
                    .map_or(std::ptr::null(), |f| f as *const c_void)
            })
        };
        Ok(Self {
            egl,
            display: egl_display,
            context,
            drawable,
            window,
            gl,
            viewport,
            subsurface,
            surface,
            queue,
            connection,
            _pass: pass,
        })
    }

    /// Moves and sizes the surface. The position applies with the parent's next frame.
    fn place(&self, p: Placement) {
        let scale = f64::from(if p.scale > 0.0 { p.scale } else { 1.0 });
        let logical = |v: i32| (f64::from(v) / scale).round() as i32;
        self.window.resize(p.width, p.height, 0, 0);
        self.subsurface.set_position(logical(p.x), logical(p.y));
        self.viewport
            .set_destination(logical(p.width).max(1), logical(p.height).max(1));
    }

    fn show(&mut self) -> Result<()> {
        self.egl.swap_buffers(self.display, self.drawable)?;
        // GPUI reads the connection; the events for our queue (which output the surface is
        // on) pile up unless taken.
        self.queue.dispatch_pending(&mut Events)?;
        flush(&self.connection)?;
        Ok(())
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        let _ = self.egl.make_current(self.display, None, None, None);
        let _ = self.egl.destroy_surface(self.display, self.drawable);
        let _ = self.egl.destroy_context(self.display, self.context);
        // The display stays initialised: GPUI may be using the same one.
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
        let _ = self.connection.flush();
    }
}

const VERTEX: &str = "#version 300 es
out vec2 at;
void main() {
    at = vec2(gl_VertexID & 1, gl_VertexID >> 1);
    gl_Position = vec4(at.x * 2.0 - 1.0, 1.0 - at.y * 2.0, 0.0, 1.0);
}";

/// BT.709 to RGB.
const FRAGMENT: &str = "#version 300 es
precision highp float;
in vec2 at;
out vec4 colour;
uniform sampler2D luma, chroma, chroma_v;
uniform bool planar, full_range;
void main() {
    float y = texture(luma, at).r;
    vec2 c = planar
        ? vec2(texture(chroma, at).r, texture(chroma_v, at).r)
        : texture(chroma, at).rg;
    if (full_range) {
        c -= 128.0 / 255.0;
    } else {
        y = (y * 255.0 - 16.0) / 219.0;
        c = (c * 255.0 - 128.0) / 224.0;
    }
    colour = vec4(y + 1.5748 * c.y, y - 0.18732 * c.x - 0.46812 * c.y, y + 1.8556 * c.x, 1.0);
}";

/// One source's newest picture, on the GPU.
struct Slot {
    textures: [glow::Texture; 3],
    size: (u32, u32),
    planar: bool,
    full_range: bool,
}

/// Presents decoded frames on a subsurface of a GPUI window.
pub struct Presenter {
    surface: Canvas,
    program: glow::Program,
    planar: Option<glow::UniformLocation>,
    full_range: Option<glow::UniformLocation>,
    placement: SharedPlacement,
    tiles: SharedTiles,
    /// What the surface was last laid out for.
    placed: Placement,
    layout_for: Vec<View>,
    rects: HashMap<SourceId, Edges>,
    slots: HashMap<SourceId, Slot>,
    gpu_failures: u32,
}

impl std::fmt::Debug for Presenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Presenter")
            .field("placed", &self.placed)
            .field("views", &self.layout_for)
            .finish_non_exhaustive()
    }
}

impl Presenter {
    /// Attaches to a GPUI window. The presenter belongs to the calling thread. Wayland never
    /// tears, so there is no vsync to choose.
    pub fn open(
        window: NativeWindow,
        placement: SharedPlacement,
        tiles: SharedTiles,
        _vsync: bool,
    ) -> Result<Self> {
        let surface = Canvas::new(window).context("creating the video surface")?;
        let gl = &surface.gl;
        // SAFETY: the context is current on this thread.
        let (program, planar, full_range) = unsafe {
            tracing::info!(
                renderer = gl.get_parameter_string(glow::RENDERER),
                "video surface attached"
            );
            let program = link(gl)?;
            gl.use_program(Some(program));
            for (unit, name) in (0..).zip(["luma", "chroma", "chroma_v"]) {
                gl.uniform_1_i32(gl.get_uniform_location(program, name).as_ref(), unit);
            }
            gl.pixel_store_i32(glow::UNPACK_ALIGNMENT, 1);
            (
                program,
                gl.get_uniform_location(program, "planar"),
                gl.get_uniform_location(program, "full_range"),
            )
        };
        Ok(Self {
            surface,
            program,
            planar,
            full_range,
            placement,
            tiles,
            placed: Placement::default(),
            layout_for: Vec::new(),
            rects: HashMap::new(),
            slots: HashMap::new(),
            gpu_failures: 0,
        })
    }

    /// A decoder whose pictures this presenter takes.
    #[allow(clippy::unused_self)] // on Windows it shares the presenter's device
    pub fn decoder(&self, _width: u32, _height: u32) -> Result<Decoder, CodecError> {
        let decoder = if self.gpu_failures < GPU_FAILURES {
            FfmpegDecoder::new()?
        } else {
            FfmpegDecoder::open(None)?
        };
        tracing::info!(on = decoder.name(), "decoder ready");
        Ok(decoder)
    }

    /// Counts a stream the decoder could not take.
    pub fn decode_failed(&mut self) {
        self.gpu_failures += 1;
        if self.gpu_failures == GPU_FAILURES {
            tracing::warn!("the GPU keeps failing to decode; using the CPU");
        }
    }

    /// Follows the video area and the visible views. Returns whether anything moved; `None`
    /// while there is no video area.
    fn sync(&mut self, visible: &[View]) -> Option<bool> {
        let p = *self.placement.lock().expect("placement poisoned");
        if p.width <= 0 || p.height <= 0 {
            return None;
        }
        if p == self.placed && visible == self.layout_for {
            return Some(false);
        }
        if p != self.placed {
            self.surface.place(p);
            self.placed = p;
        }
        self.layout_for = visible.to_vec();
        self.rects = layout(visible, (p.width.cast_unsigned(), p.height.cast_unsigned()));
        let gone: Vec<SourceId> = self
            .slots
            .keys()
            .filter(|id| !self.rects.contains_key(id))
            .copied()
            .collect();
        for id in gone {
            self.drop_slot(id);
        }
        *self.tiles.lock().expect("tiles poisoned") = tiles(visible, &self.rects, (p.x, p.y));
        Some(true)
    }

    /// Draws again if the window was resized or other views were chosen since the last
    /// present. A still screen on the host sends no pictures that would do it.
    pub fn refresh(&mut self, visible: &[View]) -> Result<()> {
        if self.sync(visible) == Some(true) {
            self.draw()?;
        }
        Ok(())
    }

    /// Takes one source's new picture and draws every visible source's latest. Returns whether
    /// it did: there may be no video area yet.
    pub fn present(
        &mut self,
        source: SourceId,
        frame: &DecodedFrame,
        visible: &[View],
    ) -> Result<bool> {
        if self.sync(visible).is_none() || !self.rects.contains_key(&source) {
            return Ok(false);
        }
        self.upload(source, frame);
        self.draw()?;
        Ok(true)
    }

    fn upload(&mut self, source: SourceId, frame: &DecodedFrame) {
        let size = (frame.width(), frame.height());
        if self
            .slots
            .get(&source)
            .is_some_and(|s| s.size != size || s.planar != frame.planar())
        {
            self.drop_slot(source);
        }
        let gl = &self.surface.gl;
        let int = |v: usize| i32::try_from(v).unwrap_or(i32::MAX);
        // Width, height, bytes per texel and format of each plane.
        let (w, h) = (int(size.0 as usize), int(size.1 as usize));
        let (cw, ch) = ((w + 1) / 2, (h + 1) / 2);
        let plane = |i: usize| match (i, frame.planar()) {
            (0, _) => (w, h, 1, glow::R8, glow::RED),
            (_, true) => (cw, ch, 1, glow::R8, glow::RED),
            (_, false) => (cw, ch, 2, glow::RG8, glow::RG),
        };
        let planes = frame.planes();
        // SAFETY: the context is current on this thread, and each slice holds the rows its
        // texture is told to read.
        unsafe {
            let slot = self.slots.entry(source).or_insert_with(|| Slot {
                textures: std::array::from_fn(|i| {
                    let texture = gl.create_texture().expect("GL texture");
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                    if i < planes.len() {
                        let (w, h, _, internal, _) = plane(i);
                        gl.tex_storage_2d(glow::TEXTURE_2D, 1, internal, w, h);
                    }
                    for (name, value) in [
                        (glow::TEXTURE_MIN_FILTER, glow::LINEAR),
                        (glow::TEXTURE_MAG_FILTER, glow::LINEAR),
                        (glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE),
                        (glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE),
                    ] {
                        gl.tex_parameter_i32(glow::TEXTURE_2D, name, value.cast_signed());
                    }
                    texture
                }),
                size,
                planar: frame.planar(),
                full_range: false,
            });
            slot.full_range = frame.full_range();
            for (i, data) in planes.iter().enumerate() {
                let (w, h, texel, _, format) = plane(i);
                gl.bind_texture(glow::TEXTURE_2D, Some(slot.textures[i]));
                gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, int(data.stride) / texel);
                gl.tex_sub_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    0,
                    0,
                    w,
                    h,
                    format,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(Some(data.data)),
                );
            }
        }
    }

    fn draw(&mut self) -> Result<()> {
        let gl = &self.surface.gl;
        // SAFETY: the context is current on this thread and every object is live.
        unsafe {
            gl.viewport(0, 0, self.placed.width, self.placed.height);
            gl.clear_color(0.0, 0.0, 0.0, 1.0);
            gl.clear(glow::COLOR_BUFFER_BIT);
            for (id, slot) in &self.slots {
                let Some(r) = self.rects.get(id) else {
                    continue;
                };
                for (unit, texture) in (0..).zip(slot.textures) {
                    gl.active_texture(glow::TEXTURE0 + unit);
                    gl.bind_texture(glow::TEXTURE_2D, Some(texture));
                }
                gl.active_texture(glow::TEXTURE0);
                gl.uniform_1_i32(self.planar.as_ref(), slot.planar.into());
                gl.uniform_1_i32(self.full_range.as_ref(), slot.full_range.into());
                // GL counts rows from the bottom.
                gl.viewport(
                    r.left,
                    self.placed.height - r.bottom,
                    r.right - r.left,
                    r.bottom - r.top,
                );
                gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            }
        }
        self.surface.show()
    }

    fn drop_slot(&mut self, source: SourceId) {
        if let Some(slot) = self.slots.remove(&source) {
            for texture in slot.textures {
                // SAFETY: the context is current and the texture ours.
                unsafe { self.surface.gl.delete_texture(texture) };
            }
        }
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        for id in self.slots.keys().copied().collect::<Vec<_>>() {
            self.drop_slot(id);
        }
        // SAFETY: the context is current until `surface` drops, after this.
        unsafe { self.surface.gl.delete_program(self.program) };
        self.tiles.lock().expect("tiles poisoned").clear();
    }
}

/// Compiles the shaders.
///
/// # Safety
/// `gl` must be current on this thread.
unsafe fn link(gl: &glow::Context) -> Result<glow::Program> {
    // SAFETY: the caller's promise.
    unsafe {
        let program = gl.create_program().map_err(anyhow::Error::msg)?;
        for (kind, source) in [
            (glow::VERTEX_SHADER, VERTEX),
            (glow::FRAGMENT_SHADER, FRAGMENT),
        ] {
            let shader = gl.create_shader(kind).map_err(anyhow::Error::msg)?;
            gl.shader_source(shader, source);
            gl.compile_shader(shader);
            anyhow::ensure!(
                gl.get_shader_compile_status(shader),
                "shader: {}",
                gl.get_shader_info_log(shader)
            );
            gl.attach_shader(program, shader);
            gl.delete_shader(shader);
        }
        gl.link_program(program);
        anyhow::ensure!(
            gl.get_program_link_status(program),
            "shaders: {}",
            gl.get_program_info_log(program)
        );
        Ok(program)
    }
}
