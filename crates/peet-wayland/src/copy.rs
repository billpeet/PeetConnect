//! Pictures of an output or a window through `ext_image_copy_capture_v1`.
//!
//! We hand the compositor a buffer in shared memory, and it fills it the next time it composes
//! something new; a still screen costs nothing.
//!
//! The pointer is painted into the picture, for whoever wants to see it. The protocol can also tell
//! where it is and copy its image apart from the picture, but not on Hyprland (seen in 0.57.2, and
//! the same code is in 0.54): that image is always empty, and a window that closes while a client
//! watches the pointer over it takes the compositor down with it. Do not use
//! `create_pointer_cursor_session` before both are fixed.
//!
//! Each [`ScreenCopy`] has its own connection, so that waiting for its pictures needs no other
//! thread.

use std::os::fd::AsFd;
use std::time::{Duration, Instant};

use rustix::event::{poll, PollFd, PollFlags, Timespec};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_output::{self, WlOutput},
    wl_registry::{self, WlRegistry},
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

use crate::desktop::{flush, Error};
use crate::hyprland::window_id;

/// How long the compositor gets to say what kind of buffer it wants.
const PATIENCE: Duration = Duration::from_secs(5);

/// How soon a copy that failed is tried again.
const RETRY: Duration = Duration::from_millis(16);

/// How long after the last picture of a window a new one is asked for even if nothing seems to have
/// changed. A window that changes between a picture and the request for the next one is not copied
/// until something changes again; Hyprland makes up for that on displays, not for windows. It
/// starts over for a session that has been quiet for half a second.
const QUIET: Duration = Duration::from_millis(700);

/// How long to wait after a picture to get `fps` of them a second from a display that shows
/// `refresh`. They come in step with the display, so asking half a refresh early gets the one
/// that is due. A display no faster than that gets no pause: the time is needed to not miss its
/// next one.
fn pause(fps: f64, refresh: f64) -> Duration {
    if refresh < fps * 1.1 {
        return Duration::ZERO;
    }
    Duration::from_secs_f64(1.0 / fps - 0.5 / refresh)
}

/// How the pixels of a [`Picture`] are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Bytes in the order blue, green, red, unused.
    Bgrx,
    /// Bytes in the order red, green, blue, unused.
    Rgbx,
    /// Little-endian words with red in the lowest ten bits, then green and blue.
    Rgb10,
    /// The same with blue lowest.
    Bgr10,
}

impl Layout {
    fn of(format: Format) -> Option<Self> {
        Some(match format {
            Format::Xrgb8888 | Format::Argb8888 => Self::Bgrx,
            Format::Xbgr8888 | Format::Abgr8888 => Self::Rgbx,
            Format::Xbgr2101010 | Format::Abgr2101010 => Self::Rgb10,
            Format::Xrgb2101010 | Format::Argb2101010 => Self::Bgr10,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: u32,
    pub layout: Layout,
    pub data: &'a [u8],
}

#[derive(Debug, Clone, Copy)]
pub enum Source<'a> {
    /// An output, by connector name.
    Output(&'a str),
    Window(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Copy {
    /// Nothing asked for.
    Idle,
    InFlight,
    Ready,
    Failed,
}

/// One capture session: the buffer it wants and the copy under way.
#[derive(Debug)]
struct Session {
    size: (u32, u32),
    formats: Vec<Format>,
    /// Told since the last `done`.
    next_formats: Vec<Format>,
    next_size: (u32, u32),
    constrained: bool,
    stopped: bool,
    copy: Copy,
    proxy: Option<ExtImageCopyCaptureSessionV1>,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    buffer: Option<Buffer>,
}

impl Session {
    fn new() -> Self {
        Self {
            size: (0, 0),
            formats: Vec::new(),
            next_formats: Vec::new(),
            next_size: (0, 0),
            constrained: false,
            stopped: false,
            copy: Copy::Idle,
            proxy: None,
            frame: None,
            buffer: None,
        }
    }

    /// Asks for the next picture.
    fn request(&mut self, shm: &WlShm, qh: &QueueHandle<State>) -> Result<(), Error> {
        let Some(proxy) = self.proxy.as_ref().filter(|_| self.constrained) else {
            return Ok(());
        };
        let format = self
            .formats
            .iter()
            .copied()
            .find(|f| Layout::of(*f).is_some())
            .ok_or_else(|| {
                Error::Refused(format!("no usable picture format in {:?}", self.formats))
            })?;
        let fits = |b: &Buffer| b.size == self.size && b.format == format;
        if !self.buffer.as_ref().is_some_and(fits) {
            self.buffer = None;
            self.buffer = Some(Buffer::new(shm, self.size, format, qh)?);
        }
        let buffer = self.buffer.as_ref().expect("made above");
        let frame = proxy.create_frame(qh, ());
        frame.attach_buffer(&buffer.proxy);
        // All of it: the buffer's old contents are of no use to us.
        frame.damage_buffer(0, 0, self.size.0 as i32, self.size.1 as i32);
        frame.capture();
        self.frame = Some(frame);
        self.copy = Copy::InFlight;
        Ok(())
    }

    /// Lets go of a finished copy.
    fn finish(&mut self) {
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
        self.copy = Copy::Idle;
    }

    fn close(&mut self) {
        self.finish();
        if let Some(proxy) = self.proxy.take() {
            proxy.destroy();
        }
        self.constrained = false;
    }
}

/// Shared memory the compositor writes pictures into.
#[derive(Debug)]
struct Buffer {
    proxy: WlBuffer,
    size: (u32, u32),
    format: Format,
    memory: *mut std::ffi::c_void,
    len: usize,
}

// SAFETY: the mapping is this buffer's own and may be read and unmapped from any thread.
unsafe impl Send for Buffer {}

impl Buffer {
    fn new(
        shm: &WlShm,
        size: (u32, u32),
        format: Format,
        qh: &QueueHandle<State>,
    ) -> Result<Self, Error> {
        use rustix::{fs, mm};
        let failed = |e: rustix::io::Errno| Error::Refused(format!("memory for the picture: {e}"));
        let bytes = u64::from(size.0) * 4 * u64::from(size.1);
        let pool_size = i32::try_from(bytes)
            .ok()
            .filter(|b| *b > 0)
            .ok_or_else(|| Error::Refused(format!("a picture of {}x{}", size.0, size.1)))?;
        let fd = fs::memfd_create("peetconnect-screen", fs::MemfdFlags::CLOEXEC).map_err(failed)?;
        fs::ftruncate(&fd, bytes).map_err(failed)?;
        let len = bytes as usize;
        // SAFETY: a new mapping, placed by the kernel, of a file that is `len` long and that
        // nobody shortens (the compositor only maps it).
        let memory = unsafe {
            mm::mmap(
                std::ptr::null_mut(),
                len,
                mm::ProtFlags::READ,
                mm::MapFlags::SHARED,
                &fd,
                0,
            )
        }
        .map_err(failed)?;
        let pool = shm.create_pool(fd.as_fd(), pool_size, qh, ());
        let proxy = pool.create_buffer(
            0,
            size.0 as i32,
            size.1 as i32,
            size.0 as i32 * 4,
            format,
            qh,
            (),
        );
        pool.destroy();
        Ok(Self {
            proxy,
            size,
            format,
            memory,
            len,
        })
    }

    /// The pixels. Only to be read while no copy is in flight.
    fn data(&self) -> &[u8] {
        // SAFETY: mapped for as long as `self` lives, and `ScreenCopy` calls this only when the
        // compositor said that it has finished writing and before it gets the buffer again.
        unsafe { std::slice::from_raw_parts(self.memory.cast(), self.len) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        self.proxy.destroy();
        // SAFETY: mapped by `new` with this length, and no borrow of it outlives `self`.
        let _ = unsafe { rustix::mm::munmap(self.memory, self.len) };
    }
}

struct State {
    outputs: Vec<(WlOutput, String)>,
    /// Of the fastest display, in pictures a second.
    refresh: f64,
    windows: Vec<(ExtForeignToplevelHandleV1, Option<u64>)>,
    screen: Session,
}

/// A running capture of one output or window.
pub struct ScreenCopy {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    shm: WlShm,
    /// Between a picture and asking for the next one.
    pause: Duration,
    not_before: Instant,
    /// When to look once more; see [`QUIET`].
    look_again: Option<Instant>,
    /// The copy under way is such a look.
    looking: bool,
    window: bool,
}

impl std::fmt::Debug for ScreenCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenCopy")
            .field("size", &self.state.screen.size)
            .finish_non_exhaustive()
    }
}

impl ScreenCopy {
    /// Starts copying at up to `fps` pictures a second. With `pointer` it is part of them; a
    /// window's have it only while that window is active.
    pub fn new(source: Source<'_>, fps: u32, pointer: bool) -> Result<Self, Error> {
        let conn = Connection::connect_to_env().map_err(|e| Error::Connect(e.to_string()))?;
        let (globals, mut queue) =
            registry_queue_init::<State>(&conn).map_err(|e| Error::Connect(e.to_string()))?;
        let qh = queue.handle();
        let missing = |_| Error::Missing("ext_image_copy_capture_manager_v1");
        let manager: ExtImageCopyCaptureManagerV1 =
            globals.bind(&qh, 1..=1, ()).map_err(missing)?;
        let shm: WlShm = globals
            .bind(&qh, 1..=1, ())
            .map_err(|_| Error::Missing("wl_shm"))?;
        let mut state = State {
            outputs: Vec::new(),
            refresh: 0.0,
            windows: Vec::new(),
            screen: Session::new(),
        };
        let lost = |e: wayland_client::DispatchError| Error::Lost(e.to_string());
        globals.contents().with_list(|list| {
            for g in list {
                if g.interface == WlOutput::interface().name && g.version >= 4 {
                    let output = globals.registry().bind(g.name, 4, &qh, ());
                    state.outputs.push((output, String::new()));
                }
            }
        });
        let wanted = match source {
            Source::Output(name) => {
                queue.roundtrip(&mut state).map_err(lost)?;
                let output = state
                    .outputs
                    .iter()
                    .find(|(_, n)| n == name)
                    .map(|(output, _)| output)
                    .ok_or_else(|| Error::NotFound(format!("output {name}")))?;
                let sources: ExtOutputImageCaptureSourceManagerV1 = globals
                    .bind(&qh, 1..=1, ())
                    .map_err(|_| Error::Missing("ext_output_image_capture_source_manager_v1"))?;
                sources.create_source(output, &qh, ())
            }
            Source::Window(id) => {
                let _list: ExtForeignToplevelListV1 = globals
                    .bind(&qh, 1..=1, ())
                    .map_err(|_| Error::Missing("ext_foreign_toplevel_list_v1"))?;
                queue.roundtrip(&mut state).map_err(lost)?;
                let window = state
                    .windows
                    .iter()
                    .find(|(_, known)| *known == Some(id))
                    .map(|(window, _)| window)
                    .ok_or_else(|| Error::NotFound(format!("window {id:#x}")))?;
                let sources: ExtForeignToplevelImageCaptureSourceManagerV1 =
                    globals.bind(&qh, 1..=1, ()).map_err(|_| {
                        Error::Missing("ext_foreign_toplevel_image_capture_source_manager_v1")
                    })?;
                sources.create_source(window, &qh, ())
            }
        };
        let options = if pointer {
            Options::PaintCursors
        } else {
            Options::empty()
        };
        state.screen.proxy = Some(manager.create_session(&wanted, options, &qh, ()));
        let now = Instant::now();
        let mut copy = Self {
            pause: pause(f64::from(fps.max(1)), state.refresh),
            conn,
            queue,
            state,
            shm,
            not_before: now,
            look_again: None,
            looking: false,
            window: matches!(source, Source::Window(_)),
        };
        let deadline = now + PATIENCE;
        while !copy.state.screen.constrained {
            if copy.state.screen.stopped {
                return Err(Error::Refused("the source cannot be captured".into()));
            }
            if !copy.wait(deadline)? {
                return Err(Error::Timeout);
            }
        }
        Ok(copy)
    }

    /// Size of the pictures, in pixels.
    pub fn size(&self) -> (u32, u32) {
        self.state.screen.size
    }

    /// Nothing more will come: the window closed or the output went away.
    pub fn stopped(&self) -> bool {
        self.state.screen.stopped
    }

    /// Waits for a new picture, up to `timeout`, and hands it to `take`. False when none came.
    pub fn next(
        &mut self,
        timeout: Duration,
        mut take: impl FnMut(Picture<'_>),
    ) -> Result<bool, Error> {
        let deadline = Instant::now() + timeout;
        loop {
            let taken = self.take_picture(&mut take);
            // Ask for the next one straight away, so that no change is missed meanwhile.
            self.request()?;
            if taken {
                return Ok(true);
            }
            let now = Instant::now();
            if self.state.screen.stopped || now >= deadline {
                return Ok(false);
            }
            let mut until = self.look_again.map_or(deadline, |at| deadline.min(at));
            if self.state.screen.copy == Copy::Idle && self.not_before > now {
                until = until.min(self.not_before);
            }
            self.wait(until)?;
        }
    }

    fn take_picture(&mut self, take: &mut impl FnMut(Picture<'_>)) -> bool {
        let screen = &mut self.state.screen;
        match screen.copy {
            Copy::Ready => {
                if let Some(buffer) = &screen.buffer {
                    take(Picture {
                        width: buffer.size.0,
                        height: buffer.size.1,
                        stride: buffer.size.0 * 4,
                        layout: Layout::of(buffer.format).expect("chosen by `request`"),
                        data: buffer.data(),
                    });
                }
                screen.finish();
                self.not_before = Instant::now() + self.pause;
                let last = std::mem::take(&mut self.looking);
                self.look_again = (self.window && !last).then(|| Instant::now() + QUIET);
                true
            }
            Copy::Failed => {
                screen.finish();
                // Most often its size changed, and the new one is already known.
                self.not_before = Instant::now() + RETRY;
                false
            }
            Copy::Idle | Copy::InFlight => false,
        }
    }

    fn request(&mut self) -> Result<(), Error> {
        let screen = &mut self.state.screen;
        if self.look_again.is_some_and(|at| Instant::now() >= at) {
            self.look_again = None;
            self.looking = true;
            screen.finish();
        }
        if screen.copy == Copy::Idle && !screen.stopped && Instant::now() >= self.not_before {
            screen.request(&self.shm, &self.queue.handle())?;
        }
        flush(&self.conn)
    }

    /// Handles what the compositor sends next. False when nothing came by `deadline`.
    fn wait(&mut self, deadline: Instant) -> Result<bool, Error> {
        let lost = |e: &dyn std::fmt::Display| Error::Lost(e.to_string());
        flush(&self.conn)?;
        let Some(guard) = self.queue.prepare_read() else {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(|e| lost(&e))?;
            return Ok(true);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let left = Timespec::try_from(left).map_err(|e| lost(&e))?;
        let mut fds = [PollFd::from_borrowed_fd(
            guard.connection_fd(),
            PollFlags::IN,
        )];
        match poll(&mut fds, Some(&left)) {
            Ok(0) => return Ok(false),
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => return Ok(true),
            Err(err) => return Err(lost(&err)),
        }
        match guard.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(lost(&err)),
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| lost(&e))?;
        Ok(true)
    }
}

impl Drop for ScreenCopy {
    fn drop(&mut self) {
        self.state.screen.close();
        let _ = flush(&self.conn);
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Name { name } => {
                if let Some(known) = state.outputs.iter_mut().find(|(o, _)| o == output) {
                    known.1 = name;
                }
            }
            // In thousandths. The other modes of a display do not matter, but come only from
            // compositors older than this protocol.
            wl_output::Event::Mode { refresh, .. } => {
                state.refresh = state.refresh.max(f64::from(refresh) / 1000.0);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            state.windows.push((toplevel, None));
        }
    }

    event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        window: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if let Some(known) = state.windows.iter_mut().find(|(w, _)| w == window) {
                    known.1 = window_id(&identifier);
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                state.windows.retain(|(w, _)| w != window);
                window.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let session = &mut state.screen;
        match event {
            Event::BufferSize { width, height } => session.next_size = (width, height),
            Event::ShmFormat {
                format: WEnum::Value(format),
            } => session.next_formats.push(format),
            Event::Done => {
                session.size = session.next_size;
                session.formats = std::mem::take(&mut session.next_formats);
                session.constrained = true;
            }
            Event::Stopped => session.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        let session = &mut state.screen;
        if session.frame.as_ref() != Some(proxy) {
            return;
        }
        match event {
            Event::Ready => session.copy = Copy::Ready,
            Event::Failed { reason } => {
                tracing::debug!(?reason, "copying failed");
                session.copy = Copy::Failed;
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: ExtOutputImageCaptureSourceManagerV1);
delegate_noop!(State: ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pauses_only_for_displays_that_are_faster() {
        assert_eq!(pause(60.0, 59.95), Duration::ZERO);
        assert_eq!(pause(60.0, 0.0), Duration::ZERO);
        // Every other picture of a 60 Hz display, asked for between the two.
        let half = pause(30.0, 60.0).as_secs_f64();
        assert!((half - 0.025).abs() < 1e-6, "{half}");
        assert!(pause(60.0, 144.0) < Duration::from_secs(1) / 60);
    }
}
