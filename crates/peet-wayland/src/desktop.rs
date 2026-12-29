//! The compositor connection: one event thread, shared state, and requests from any thread.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use peet_proto::Rect;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_output, wl_registry, wl_seat};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_plasma::dpms::client::{
    org_kde_kwin_dpms::{self, OrgKdeKwinDpms},
    org_kde_kwin_dpms_manager::OrgKdeKwinDpmsManager,
};
use wayland_protocols_plasma::output_order::v1::client::kde_output_order_v1::{
    self, KdeOutputOrderV1,
};
use wayland_protocols_plasma::plasma_window_management::client::{
    org_kde_plasma_window::{self, OrgKdePlasmaWindow},
    org_kde_plasma_window_management::{self, OrgKdePlasmaWindowManagement},
};
use wayland_protocols_plasma::screencast::v1::client::{
    zkde_screencast_stream_unstable_v1::{self, ZkdeScreencastStreamUnstableV1},
    zkde_screencast_unstable_v1::{self, ZkdeScreencastUnstableV1},
};

use crate::clipboard::Clipboard;
use crate::layout::{self, Output};

/// `org_kde_kwin_fake_input` with `keyboard_keysym` (version 6), newer than the copy in
/// `wayland-protocols-plasma`.
mod fake_input {
    #![allow(dead_code, non_camel_case_types, unused_unsafe, unused_variables)]
    #![allow(non_upper_case_globals, non_snake_case, unused_imports)]
    #![allow(
        missing_docs,
        missing_debug_implementations,
        clippy::all,
        clippy::pedantic
    )]
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("./protocols/fake-input.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("./protocols/fake-input.xml");
}
use fake_input::org_kde_kwin_fake_input::OrgKdeKwinFakeInput;

#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("no Wayland session to connect to: {0}")]
    Connect(String),
    #[error("the connection to the compositor was lost: {0}")]
    Lost(String),
    /// The compositor does not offer an interface to this program.
    #[error(
        "the compositor does not offer {0}. PeetConnect's host needs KDE Plasma 6 (Wayland), and \
         its .desktop file (peetconnect-host.desktop) installed with this executable's path"
    )]
    Missing(&'static str),
    #[error("the compositor refused the screen stream: {0}")]
    Refused(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("the compositor did not answer in time")]
    Timeout,
}

/// A top-level window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// Derived from the compositor's UUID for the window, so it stays the same for its lifetime.
    pub id: u64,
    pub uuid: String,
    pub title: String,
    pub app_id: String,
    pub pid: u32,
    /// Frame rectangle in virtual desktop pixels.
    pub bounds: Rect,
    pub minimized: bool,
    pub active: bool,
}

const STATE_ACTIVE: u32 = 0x1;
const STATE_MINIMIZED: u32 = 0x2;
const STATE_SKIP_TASKBAR: u32 = 0x1000;

struct OutputEntry {
    output: wl_output::WlOutput,
    xdg: Option<ZxdgOutputV1>,
    dpms: Option<OrgKdeKwinDpms>,
    /// `None` until reported.
    powered: Option<bool>,
    name: String,
    description: String,
    mode: (u32, u32),
    transform: u32,
    position: (i32, i32),
    size: (u32, u32),
}

struct WindowEntry {
    proxy: OrgKdePlasmaWindow,
    uuid: String,
    title: String,
    app_id: String,
    pid: u32,
    state: u32,
    geometry: Option<Rect>,
    ready: bool,
}

#[derive(Default)]
struct State {
    outputs: BTreeMap<u32, OutputEntry>,
    /// Connector names, primary first.
    order: Vec<String>,
    order_pending: Vec<String>,
    windows: HashMap<u32, WindowEntry>,
    /// Window UUIDs, bottom to top.
    stacking: Vec<String>,
    lost: Option<String>,
}

pub(crate) struct Shared {
    state: Mutex<State>,
    changed: Condvar,
    pub(crate) clipboard: Clipboard,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("compositor state poisoned")
    }
}

/// The event queue's dispatch target; everything of interest is in [`Shared`].
pub(crate) struct Events {
    shared: Arc<Shared>,
    xdg_output: Option<ZxdgOutputManagerV1>,
    dpms: Option<OrgKdeKwinDpmsManager>,
}

/// The process's connection to the compositor.
pub struct Desktop {
    pub(crate) conn: Connection,
    pub(crate) qh: QueueHandle<Events>,
    pub(crate) shared: Arc<Shared>,
    screencast: Option<ZkdeScreencastUnstableV1>,
    fake_input: Option<(wl_registry::WlRegistry, u32, u32)>,
    /// See [`Desktop::keep_input_present`].
    presence: OnceLock<OrgKdeKwinFakeInput>,
    window_management: bool,
    pub(crate) data_control: Option<(ExtDataControlManagerV1, ExtDataControlDeviceV1)>,
}

impl std::fmt::Debug for Desktop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Desktop")
            .field("screencast", &self.screencast.is_some())
            .field("fake_input", &self.fake_input.is_some())
            .field("window_management", &self.window_management)
            .field("data_control", &self.data_control.is_some())
            .finish_non_exhaustive()
    }
}

static CURRENT: Mutex<Option<Arc<Desktop>>> = Mutex::new(None);

impl Desktop {
    /// The shared connection, opened on first use and again after the compositor restarted.
    pub fn get() -> Result<Arc<Self>, Error> {
        let mut current = CURRENT.lock().expect("desktop poisoned");
        if let Some(desktop) = current.as_ref() {
            if desktop.shared.lock().lost.is_none() {
                return Ok(desktop.clone());
            }
        }
        let desktop = Arc::new(Self::connect()?);
        *current = Some(desktop.clone());
        Ok(desktop)
    }

    fn connect() -> Result<Self, Error> {
        let conn = Connection::connect_to_env().map_err(|e| Error::Connect(e.to_string()))?;
        let (globals, mut queue) =
            registry_queue_init::<Events>(&conn).map_err(|e| Error::Connect(e.to_string()))?;
        let qh = queue.handle();
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            changed: Condvar::new(),
            clipboard: Clipboard::default(),
        });
        let mut events = Events {
            shared: shared.clone(),
            xdg_output: globals.bind(&qh, 2..=3, ()).ok(),
            dpms: globals.bind(&qh, 1..=1, ()).ok(),
        };
        let _: Option<KdeOutputOrderV1> = globals.bind(&qh, 1..=1, ()).ok();
        // Up to 16: from 17 the stacking order is fetched rather than sent.
        let windows: Option<OrgKdePlasmaWindowManagement> = globals.bind(&qh, 13..=16, ()).ok();
        let screencast: Option<ZkdeScreencastUnstableV1> = globals.bind(&qh, 1..=4, ()).ok();
        let seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=1, ()).ok();
        let manager: Option<ExtDataControlManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let data_control = manager.zip(seat).map(|(manager, seat)| {
            let device = manager.get_data_device(&seat, &qh, ());
            (manager, device)
        });
        let mut fake_input = None;
        globals.contents().with_list(|list| {
            for g in list {
                if g.interface == wl_output::WlOutput::interface().name {
                    events.add_output(globals.registry(), g.name, g.version, &qh);
                } else if g.interface == OrgKdeKwinFakeInput::interface().name {
                    fake_input = Some((globals.registry().clone(), g.name, g.version.min(6)));
                }
            }
        });
        // The first round trip answers the binds above, the second the objects they created
        // (each output's logical size, each window's properties).
        for _ in 0..3 {
            queue
                .roundtrip(&mut events)
                .map_err(|e| Error::Connect(e.to_string()))?;
        }
        let desktop = Self {
            conn,
            qh,
            shared: shared.clone(),
            screencast,
            fake_input,
            presence: OnceLock::new(),
            window_management: windows.is_some(),
            data_control,
        };
        tracing::debug!(?desktop, "connected to the compositor");
        std::thread::Builder::new()
            .name("wayland".into())
            .spawn(move || {
                let err = loop {
                    if let Err(err) = queue.blocking_dispatch(&mut events) {
                        break err.to_string();
                    }
                };
                tracing::warn!(%err, "lost the connection to the compositor");
                shared.lock().lost = Some(err);
                shared.changed.notify_all();
            })
            .map_err(|e| Error::Connect(e.to_string()))?;
        Ok(desktop)
    }

    pub(crate) fn flush(&self) -> Result<(), Error> {
        flush(&self.conn)
    }

    /// Whether the compositor lets us show and control this desktop. The error names the first
    /// thing it does not offer.
    pub fn ready(&self) -> Result<(), Error> {
        for (offered, protocol) in [
            (self.screencast.is_some(), "zkde_screencast_unstable_v1"),
            (self.fake_input.is_some(), "org_kde_kwin_fake_input"),
            (self.window_management, "org_kde_plasma_window_management"),
        ] {
            if !offered {
                return Err(Error::Missing(protocol));
            }
        }
        Ok(())
    }

    /// Enabled outputs, primary first, then left to right.
    pub fn outputs(&self) -> Vec<Output> {
        self.shared.lock().outputs()
    }

    /// Open windows, front to back, without panels and other things a taskbar leaves out.
    pub fn windows(&self) -> Result<Vec<Window>, Error> {
        if !self.window_management {
            return Err(Error::Missing("org_kde_plasma_window_management"));
        }
        let state = self.shared.lock();
        let outputs = state.outputs();
        let depth = |uuid: &str| state.stacking.iter().position(|u| u == uuid);
        let mut windows: Vec<(Option<usize>, Window)> = state
            .windows
            .values()
            .filter(|w| w.ready && w.state & STATE_SKIP_TASKBAR == 0)
            .filter_map(|w| Some((depth(&w.uuid), w.describe(&outputs)?)))
            .collect();
        windows.sort_by_key(|(depth, w)| (std::cmp::Reverse(*depth), w.id));
        Ok(windows.into_iter().map(|(_, w)| w).collect())
    }

    /// One window, or `None` once it has closed.
    pub fn window(&self, id: u64) -> Option<Window> {
        let state = self.shared.lock();
        let outputs = state.outputs();
        state
            .windows
            .values()
            .find(|w| w.ready && window_id(&w.uuid) == id)
            .and_then(|w| w.describe(&outputs))
    }

    /// Restores a window if minimised and makes it the active one. Does nothing when it already
    /// is, so an open menu survives.
    pub fn focus_window(&self, id: u64) -> Result<(), Error> {
        {
            let state = self.shared.lock();
            let window = state
                .windows
                .values()
                .find(|w| window_id(&w.uuid) == id)
                .ok_or_else(|| Error::NotFound(format!("window {id:#x}")))?;
            if window.state & STATE_MINIMIZED != 0 {
                window.proxy.set_state(STATE_MINIMIZED, 0);
            } else if window.state & STATE_ACTIVE != 0 {
                return Ok(());
            }
            window.proxy.set_state(STATE_ACTIVE, STATE_ACTIVE);
        }
        self.flush()
    }

    /// Turns on every display that is asleep. Returns whether any was.
    pub fn wake_displays(&self) -> bool {
        let mut woke = false;
        for o in self.shared.lock().outputs.values() {
            if let (Some(dpms), Some(false)) = (&o.dpms, o.powered) {
                dpms.set(org_kde_kwin_dpms::Mode::On as u32);
                woke = true;
            }
        }
        let _ = self.flush();
        woke
    }

    /// Starts a PipeWire stream of an output, by connector name.
    pub fn stream_output(&self, name: &str) -> Result<Screencast, Error> {
        let output = self
            .shared
            .lock()
            .outputs
            .values()
            .find(|o| o.name == name)
            .map(|o| o.output.clone())
            .ok_or_else(|| Error::NotFound(format!("output {name}")))?;
        self.stream(|cast, status| cast.stream_output(&output, CURSOR_METADATA, &self.qh, status))
    }

    /// Starts a PipeWire stream of one window, which sees it even when others cover it.
    pub fn stream_window(&self, id: u64) -> Result<Screencast, Error> {
        let window = self
            .window(id)
            .ok_or_else(|| Error::NotFound(format!("window {id:#x}")))?;
        self.stream(|cast, status| {
            cast.stream_window(window.uuid, CURSOR_METADATA, &self.qh, status)
        })
    }

    fn stream(
        &self,
        start: impl FnOnce(
            &ZkdeScreencastUnstableV1,
            Arc<StreamStatus>,
        ) -> ZkdeScreencastStreamUnstableV1,
    ) -> Result<Screencast, Error> {
        let cast = self
            .screencast
            .as_ref()
            .ok_or(Error::Missing("zkde_screencast_unstable_v1"))?;
        let status = Arc::new(StreamStatus::default());
        let mut stream = Screencast {
            proxy: start(cast, status.clone()),
            conn: self.conn.clone(),
            status,
            node: 0,
        };
        self.flush()?;
        stream.node = stream.status.wait()?;
        Ok(stream)
    }

    /// A virtual input device. Each caller gets its own, so the keys it holds are its own.
    pub fn fake_input(self: &Arc<Self>) -> Result<FakeInput, Error> {
        self.keep_input_present()?;
        let device = FakeInput {
            proxy: self.input_device()?,
            desktop: self.clone(),
        };
        self.flush()?;
        Ok(device)
    }

    /// Plugs in a virtual input device that stays for as long as this connection does.
    ///
    /// Without a mouse of its own (a server, a laptop used by touch) a computer has no pointer
    /// as far as applications can tell. They ask for one when a device appears, and miss what
    /// it does until then, so the device must be there before the first click.
    pub fn keep_input_present(&self) -> Result<(), Error> {
        if self.presence.get().is_none() {
            let _ = self.presence.set(self.input_device()?);
            self.flush()?;
        }
        Ok(())
    }

    fn input_device(&self) -> Result<OrgKdeKwinFakeInput, Error> {
        let (registry, name, version) = self
            .fake_input
            .as_ref()
            .ok_or(Error::Missing("org_kde_kwin_fake_input"))?;
        if *version < 4 {
            return Err(Error::Missing("org_kde_kwin_fake_input version 4"));
        }
        let proxy: OrgKdeKwinFakeInput = registry.bind(*name, *version, &self.qh, ());
        proxy.authenticate(
            "PeetConnect".into(),
            "remote control of this computer".into(),
        );
        Ok(proxy)
    }
}

/// How long to wait for a compositor that is too busy to read what we send.
const FLUSH_PATIENCE: Duration = Duration::from_secs(5);

/// Sends what is queued. A full socket only means that the compositor is busy, during a mode
/// change say, and what did not fit stays queued.
fn flush(conn: &Connection) -> Result<(), Error> {
    let deadline = Instant::now() + FLUSH_PATIENCE;
    loop {
        match conn.flush() {
            Ok(()) => return Ok(()),
            Err(WaylandError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(Error::Lost(err.to_string())),
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            // The next flush sends it.
            tracing::warn!("the compositor is not reading its messages");
            return Ok(());
        }
        let backend = conn.backend();
        let mut fds = [PollFd::from_borrowed_fd(backend.poll_fd(), PollFlags::OUT)];
        let left = Timespec::try_from(left).expect("a few seconds");
        match poll(&mut fds, Some(&left)) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(err) => return Err(Error::Lost(err.to_string())),
        }
    }
}

const CURSOR_METADATA: u32 = zkde_screencast_unstable_v1::Pointer::Metadata as u32;

/// The first 64 bits of a window's UUID, which are random.
fn window_id(uuid: &str) -> u64 {
    uuid.chars()
        .filter_map(|c| c.to_digit(16))
        .take(16)
        .fold(0, |id, digit| id << 4 | u64::from(digit))
}

impl State {
    fn outputs(&self) -> Vec<Output> {
        let mut outputs: Vec<Output> = self
            .outputs
            .values()
            .filter(|o| o.mode.0 > 0 && o.size.0 > 0)
            .map(|o| Output {
                name: o.name.clone(),
                description: o.description.clone(),
                logical: Rect {
                    x: o.position.0,
                    y: o.position.1,
                    width: o.size.0,
                    height: o.size.1,
                },
                // Odd transforms are quarter turns.
                pixels: if o.transform % 2 == 1 {
                    (o.mode.1, o.mode.0)
                } else {
                    o.mode
                },
                bounds: Rect {
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                },
                transform: o.transform,
                primary: false,
            })
            .collect();
        layout::place(&mut outputs);
        let first = self.order.first();
        outputs.sort_by_key(|o| (Some(&o.name) != first, o.logical.x, o.logical.y));
        if let Some(primary) = outputs.first_mut() {
            primary.primary = true;
        }
        outputs
    }
}

impl WindowEntry {
    fn describe(&self, outputs: &[Output]) -> Option<Window> {
        Some(Window {
            id: window_id(&self.uuid),
            uuid: self.uuid.clone(),
            title: self.title.clone(),
            app_id: self.app_id.clone(),
            pid: self.pid,
            bounds: layout::to_pixels(outputs, self.geometry?),
            minimized: self.state & STATE_MINIMIZED != 0,
            active: self.state & STATE_ACTIVE != 0,
        })
    }
}

/// How a stream request went.
#[derive(Debug, Default)]
pub(crate) struct StreamStatus {
    /// `None` until the compositor answers.
    node: Mutex<Option<Result<u32, String>>>,
    answered: Condvar,
    closed: AtomicBool,
}

impl StreamStatus {
    fn answer(&self, result: Result<u32, String>) {
        *self.node.lock().expect("stream poisoned") = Some(result);
        self.answered.notify_all();
    }

    fn wait(&self) -> Result<u32, Error> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut node = self.node.lock().expect("stream poisoned");
        loop {
            if let Some(result) = node.take() {
                return result.map_err(Error::Refused);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Timeout);
            }
            node = self
                .answered
                .wait_timeout(node, left)
                .expect("stream poisoned")
                .0;
        }
    }
}

/// A screen stream the compositor is producing. Dropping it ends the stream.
#[derive(Debug)]
pub struct Screencast {
    proxy: ZkdeScreencastStreamUnstableV1,
    conn: Connection,
    status: Arc<StreamStatus>,
    node: u32,
}

impl Screencast {
    /// The PipeWire node to connect to.
    pub fn node(&self) -> u32 {
        self.node
    }

    /// The compositor ended the stream: the window closed or the output went away.
    pub fn closed(&self) -> bool {
        self.status.closed.load(Ordering::Relaxed)
    }
}

impl Drop for Screencast {
    fn drop(&mut self) {
        self.proxy.close();
        let _ = flush(&self.conn);
    }
}

/// A virtual pointer and keyboard.
#[derive(Debug)]
pub struct FakeInput {
    proxy: OrgKdeKwinFakeInput,
    desktop: Arc<Desktop>,
}

impl FakeInput {
    /// Moves the pointer to a virtual desktop pixel.
    pub fn move_to(&self, x: i32, y: i32) -> Result<(), Error> {
        if let Some((x, y)) = layout::to_logical(&self.desktop.outputs(), x, y) {
            self.proxy.pointer_motion_absolute(x, y);
        }
        self.desktop.flush()
    }

    /// `button` is an evdev code (`BTN_LEFT` is 0x110).
    pub fn button(&self, button: u32, pressed: bool) -> Result<(), Error> {
        self.proxy.button(button, u32::from(pressed));
        self.desktop.flush()
    }

    /// Scrolls, in the compositor's units (15 to a wheel notch); positive is down or right.
    pub fn scroll(&self, horizontal: bool, amount: f64) -> Result<(), Error> {
        self.proxy.axis(u32::from(horizontal), amount);
        self.desktop.flush()
    }

    /// `key` is an evdev code (`KEY_ESC` is 1).
    pub fn key(&self, key: u32, pressed: bool) -> Result<(), Error> {
        self.proxy.keyboard_key(key, u32::from(pressed));
        self.desktop.flush()
    }

    /// Whether [`keysym`](Self::keysym) works (Plasma 6.5 and later).
    pub fn has_keysym(&self) -> bool {
        self.proxy.version() >= 6
    }

    /// Presses or releases whatever types `keysym`, in the keyboard layout or not.
    pub fn keysym(&self, keysym: u32, pressed: bool) -> Result<(), Error> {
        self.proxy.keyboard_keysym(keysym, u32::from(pressed));
        self.desktop.flush()
    }
}

impl Drop for FakeInput {
    fn drop(&mut self) {
        if self.proxy.version() >= 5 {
            self.proxy.destroy();
            let _ = self.desktop.flush();
        }
    }
}

impl Events {
    fn add_output(
        &self,
        registry: &wl_registry::WlRegistry,
        name: u32,
        version: u32,
        qh: &QueueHandle<Self>,
    ) {
        let output: wl_output::WlOutput = registry.bind(name, version.min(4), qh, name);
        let xdg = self
            .xdg_output
            .as_ref()
            .map(|m| m.get_xdg_output(&output, qh, name));
        let dpms = self.dpms.as_ref().map(|m| m.get(&output, qh, name));
        self.shared.lock().outputs.insert(
            name,
            OutputEntry {
                output,
                xdg,
                dpms,
                powered: None,
                name: String::new(),
                description: String::new(),
                mode: (0, 0),
                transform: 0,
                position: (0, 0),
                size: (0, 0),
            },
        );
    }

    fn output(&self, name: u32, change: impl FnOnce(&mut OutputEntry)) {
        if let Some(output) = self.shared.lock().outputs.get_mut(&name) {
            change(output);
        }
    }

    fn window(&self, id: u32, change: impl FnOnce(&mut WindowEntry)) {
        if let Some(window) = self.shared.lock().windows.get_mut(&id) {
            change(window);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Events {
    fn event(
        events: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => {
                events.add_output(registry, name, version, qh);
            }
            wl_registry::Event::GlobalRemove { name } => {
                if let Some(gone) = events.shared.lock().outputs.remove(&name) {
                    if let Some(xdg) = gone.xdg {
                        xdg.destroy();
                    }
                    if let Some(dpms) = gone.dpms {
                        dpms.release();
                    }
                    if gone.output.version() >= 3 {
                        gone.output.release();
                    }
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, u32> for Events {
    fn event(
        events: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        events.output(id, |o| match event {
            wl_output::Event::Geometry {
                make,
                model,
                transform,
                ..
            } => {
                o.description = format!("{make} {model}").trim().to_string();
                o.transform = match transform {
                    WEnum::Value(t) => t as u32,
                    WEnum::Unknown(t) => t,
                };
            }
            wl_output::Event::Mode {
                flags: WEnum::Value(flags),
                width,
                height,
                ..
            } if flags.contains(wl_output::Mode::Current) => {
                o.mode = (width.max(0).cast_unsigned(), height.max(0).cast_unsigned());
            }
            wl_output::Event::Name { name } => o.name = name,
            _ => {}
        });
    }
}

impl Dispatch<ZxdgOutputV1, u32> for Events {
    fn event(
        events: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        events.output(id, |o| match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => o.position = (x, y),
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                o.size = (width.max(0).cast_unsigned(), height.max(0).cast_unsigned());
            }
            _ => {}
        });
    }
}

impl Dispatch<OrgKdeKwinDpms, u32> for Events {
    fn event(
        events: &mut Self,
        _: &OrgKdeKwinDpms,
        event: org_kde_kwin_dpms::Event,
        &id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let org_kde_kwin_dpms::Event::Mode { mode } = event {
            events.output(id, |o| {
                o.powered = Some(mode == org_kde_kwin_dpms::Mode::On as u32);
            });
        }
    }
}

impl Dispatch<KdeOutputOrderV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &KdeOutputOrderV1,
        event: kde_output_order_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut state = events.shared.lock();
        match event {
            kde_output_order_v1::Event::Output { output_name } => {
                state.order_pending.push(output_name);
            }
            kde_output_order_v1::Event::Done => {
                state.order = std::mem::take(&mut state.order_pending);
            }
            _ => {}
        }
    }
}

impl Dispatch<OrgKdePlasmaWindowManagement, ()> for Events {
    fn event(
        events: &mut Self,
        manager: &OrgKdePlasmaWindowManagement,
        event: org_kde_plasma_window_management::Event,
        (): &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            org_kde_plasma_window_management::Event::WindowWithUuid { id, uuid } => {
                let proxy = manager.get_window_by_uuid(uuid.clone(), qh, id);
                events.shared.lock().windows.insert(
                    id,
                    WindowEntry {
                        proxy,
                        uuid,
                        title: String::new(),
                        app_id: String::new(),
                        pid: 0,
                        state: 0,
                        geometry: None,
                        ready: false,
                    },
                );
            }
            org_kde_plasma_window_management::Event::StackingOrderUuidChanged { uuids } => {
                events.shared.lock().stacking = uuids.split(';').map(str::to_string).collect();
            }
            _ => {}
        }
    }
}

impl Dispatch<OrgKdePlasmaWindow, u32> for Events {
    fn event(
        events: &mut Self,
        proxy: &OrgKdePlasmaWindow,
        event: org_kde_plasma_window::Event,
        &id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use org_kde_plasma_window::Event;
        match event {
            Event::Unmapped => {
                events.shared.lock().windows.remove(&id);
                proxy.destroy();
            }
            event => events.window(id, |w| match event {
                Event::TitleChanged { title } => w.title = title,
                Event::AppIdChanged { app_id } => w.app_id = app_id,
                Event::StateChanged { flags } => w.state = flags,
                Event::PidChanged { pid } => w.pid = pid,
                Event::Geometry {
                    x,
                    y,
                    width,
                    height,
                } => {
                    w.geometry = Some(Rect {
                        x,
                        y,
                        width,
                        height,
                    });
                }
                Event::InitialState => w.ready = true,
                _ => {}
            }),
        }
    }
}

impl Dispatch<ZkdeScreencastStreamUnstableV1, Arc<StreamStatus>> for Events {
    fn event(
        _: &mut Self,
        _: &ZkdeScreencastStreamUnstableV1,
        event: zkde_screencast_stream_unstable_v1::Event,
        status: &Arc<StreamStatus>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zkde_screencast_stream_unstable_v1::Event;
        match event {
            Event::Created { node } => status.answer(Ok(node)),
            Event::Failed { error } => status.answer(Err(error)),
            Event::Closed => status.closed.store(true, Ordering::Relaxed),
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlDeviceV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_data_control_device_v1::Event;
        let clipboard = &events.shared.clipboard;
        match event {
            Event::DataOffer { id } => clipboard.offered(id),
            Event::Selection { id } => clipboard.selected(id),
            Event::PrimarySelection { id: Some(id) } => clipboard.discard(&id),
            _ => {}
        }
    }

    event_created_child!(Events, ExtDataControlDeviceV1, [
        ext_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ExtDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ExtDataControlOfferV1, ()> for Events {
    fn event(
        events: &mut Self,
        offer: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event {
            events.shared.clipboard.offers(offer, mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, Arc<str>> for Events {
    fn event(
        events: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        text: &Arc<str>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { fd, .. } => {
                Clipboard::send(text.clone(), fd);
            }
            ext_data_control_source_v1::Event::Cancelled => {
                events.shared.clipboard.replaced(source);
                source.destroy();
            }
            _ => {}
        }
    }
}

delegate_noop!(Events: ignore wl_seat::WlSeat);
delegate_noop!(Events: ZxdgOutputManagerV1);
delegate_noop!(Events: OrgKdeKwinDpmsManager);
delegate_noop!(Events: ZkdeScreencastUnstableV1);
delegate_noop!(Events: OrgKdeKwinFakeInput);
delegate_noop!(Events: ExtDataControlManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_ids_come_from_the_uuid() {
        assert_eq!(
            window_id("{0123abcd-4567-89ef-0000-111122223333}"),
            0x0123_abcd_4567_89ef
        );
    }

    struct Ignore;
    wayland_client::delegate_noop!(Ignore: ignore wayland_client::protocol::wl_callback::WlCallback);

    #[test]
    fn a_busy_compositor_loses_nothing() {
        use std::io::Read as _;
        const REQUESTS: usize = 3000;
        const SIZE: usize = 12; // of a wl_display.sync
        let (ours, mut compositor) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(ours).unwrap();
        let queue = conn.new_event_queue::<Ignore>();
        let reader = std::thread::spawn(move || {
            // By now the socket is full.
            std::thread::sleep(Duration::from_millis(300));
            let mut all = vec![0; REQUESTS * SIZE];
            compositor.read_exact(&mut all).unwrap();
            compositor
        });
        let start = Instant::now();
        for _ in 0..REQUESTS {
            conn.display().sync(&queue.handle(), ());
            flush(&conn).unwrap();
        }
        let waited = start.elapsed();
        assert!(waited > Duration::from_millis(200), "it was never busy");
        let compositor = reader.join().unwrap();
        drop(compositor);
        conn.display().sync(&queue.handle(), ());
        assert!(matches!(flush(&conn), Err(Error::Lost(_))));
    }
}
