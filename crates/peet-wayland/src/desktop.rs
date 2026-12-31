//! The compositor connection: one event thread, shared state, and requests from any thread.

use std::collections::{BTreeMap, HashMap};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use peet_proto::Rect;
use rustix::event::{poll, PollFd, PollFlags, Timespec};
use wayland_client::backend::WaylandError;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_keyboard, wl_output, wl_registry, wl_seat};
use wayland_client::{
    delegate_noop, event_created_child, Connection, Dispatch, Proxy, QueueHandle, WEnum,
};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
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
use wayland_protocols_wlr::output_power_management::v1::client::{
    zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
    zwlr_output_power_v1::{self, ZwlrOutputPowerV1},
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::clipboard::Clipboard;
use crate::hyprland::{self, Hyprland};
use crate::layout::{self, Output};
use crate::virtual_input::{self, Keyboard, Keys, TextKeys, VirtualPointer};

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
        "the compositor does not offer {0}. PeetConnect's host needs Hyprland 0.57 or later, or \
         KDE Plasma 6 (Wayland) and its .desktop file (peetconnect-host.desktop) installed with \
         this executable's path"
    )]
    Missing(&'static str),
    /// It offers what we need, but not in a way that can be used.
    #[error("Hyprland {0} is too old for PeetConnect's host, which needs 0.57 or later")]
    TooOld(String),
    #[error("the compositor refused: {0}")]
    Refused(String),
    #[error("{0} not found")]
    NotFound(String),
    #[error("the compositor did not answer in time")]
    Timeout,
}

/// A top-level window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// The compositor's own number for the window, or derived from its UUID, so it stays the same
    /// for its lifetime.
    pub id: u64,
    /// KWin's name for it. Empty elsewhere.
    pub uuid: String,
    pub title: String,
    pub app_id: String,
    pub pid: u32,
    /// Frame rectangle in virtual desktop pixels.
    pub bounds: Rect,
    /// Minimised, or behind another window of its group (Hyprland has the latter only).
    pub minimized: bool,
    pub active: bool,
}

const STATE_ACTIVE: u32 = 0x1;
const STATE_MINIMIZED: u32 = 0x2;
const STATE_SKIP_TASKBAR: u32 = 0x1000;

/// The switch of one display.
enum Power {
    Kwin(OrgKdeKwinDpms),
    Wlr(ZwlrOutputPowerV1),
}

impl Power {
    fn on(&self) {
        match self {
            Self::Kwin(dpms) => dpms.set(org_kde_kwin_dpms::Mode::On as u32),
            Self::Wlr(power) => power.set_mode(zwlr_output_power_v1::Mode::On),
        }
    }

    fn release(self) {
        match self {
            Self::Kwin(dpms) => dpms.release(),
            Self::Wlr(power) => power.destroy(),
        }
    }
}

struct OutputEntry {
    output: wl_output::WlOutput,
    xdg: Option<ZxdgOutputV1>,
    power: Option<Power>,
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
    /// Open windows on Hyprland, by its number for them.
    toplevels: Vec<(ExtForeignToplevelHandleV1, Option<u64>)>,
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
    power: Option<ZwlrOutputPowerManagerV1>,
}

/// What a connection to Hyprland has instead of KWin's protocols.
struct OnHyprland {
    /// `None` until it is found: it may come up later than the display.
    socket: Mutex<Option<Arc<Hyprland>>>,
    toplevels: bool,
    /// Whether [`ScreenCopy`](crate::ScreenCopy) works.
    copies: bool,
    pointers: Option<ZwlrVirtualPointerManagerV1>,
    keyboards: Option<ZwpVirtualKeyboardManagerV1>,
}

impl OnHyprland {
    fn socket(&self) -> Result<Arc<Hyprland>, Error> {
        let mut socket = self.socket.lock().expect("socket poisoned");
        if let Some(socket) = socket.as_ref() {
            return Ok(socket.clone());
        }
        Ok(socket.insert(Arc::new(Hyprland::find()?)).clone())
    }
}

/// Devices kept plugged in; see [`Desktop::keep_input_present`].
#[allow(dead_code)] // held, not used
enum Presence {
    Kwin(OrgKdeKwinFakeInput),
    Virtual(VirtualPointer, Keyboard),
}

/// The process's connection to the compositor.
pub struct Desktop {
    pub(crate) conn: Connection,
    pub(crate) qh: QueueHandle<Events>,
    pub(crate) shared: Arc<Shared>,
    screencast: Option<ZkdeScreencastUnstableV1>,
    fake_input: Option<(wl_registry::WlRegistry, u32, u32)>,
    /// See [`Desktop::keep_input_present`].
    presence: OnceLock<Presence>,
    window_management: bool,
    /// On Hyprland. Otherwise the compositor is taken for KWin.
    hyprland: Option<OnHyprland>,
    seat: Option<wl_seat::WlSeat>,
    pub(crate) data_control: Option<(ExtDataControlManagerV1, ExtDataControlDeviceV1)>,
}

impl std::fmt::Debug for Desktop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Desktop")
            .field("hyprland", &self.hyprland.is_some())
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
            power: globals.bind(&qh, 1..=1, ()).ok(),
        };
        let interfaces: Vec<String> = globals
            .contents()
            .with_list(|list| list.iter().map(|g| g.interface.clone()).collect());
        let hyprland = interfaces
            .iter()
            .any(|i| i.starts_with("hyprland_"))
            .then(|| {
                let toplevels: Option<ExtForeignToplevelListV1> = globals.bind(&qh, 1..=1, ()).ok();
                OnHyprland {
                    socket: Mutex::default(),
                    toplevels: toplevels.is_some(),
                    copies: interfaces
                        .iter()
                        .any(|i| i == "ext_image_copy_capture_manager_v1"),
                    pointers: globals.bind(&qh, 1..=2, ()).ok(),
                    keyboards: globals.bind(&qh, 1..=1, ()).ok(),
                }
            });
        let _: Option<KdeOutputOrderV1> = globals.bind(&qh, 1..=1, ()).ok();
        // Up to 16: from 17 the stacking order is fetched rather than sent.
        let windows: Option<OrgKdePlasmaWindowManagement> = globals.bind(&qh, 13..=16, ()).ok();
        let screencast: Option<ZkdeScreencastUnstableV1> = globals.bind(&qh, 1..=4, ()).ok();
        let seat: Option<wl_seat::WlSeat> = globals.bind(&qh, 1..=5, ()).ok();
        let manager: Option<ExtDataControlManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let data_control = manager.zip(seat.clone()).map(|(manager, seat)| {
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
            hyprland,
            seat,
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
        if let Some(h) = &self.hyprland {
            h.socket()?.check_version()?;
            for (offered, protocol) in [
                (h.copies, "ext_image_copy_capture_manager_v1"),
                (h.toplevels, "ext_foreign_toplevel_list_v1"),
                (h.pointers.is_some(), "zwlr_virtual_pointer_manager_v1"),
                (h.keyboards.is_some(), "zwp_virtual_keyboard_manager_v1"),
            ] {
                if !offered {
                    return Err(Error::Missing(protocol));
                }
            }
            return Ok(());
        }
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

    /// Whether this is Hyprland: pictures then come from [`ScreenCopy`](crate::ScreenCopy) rather
    /// than from [`stream_output`](Self::stream_output) and
    /// [`stream_window`](Self::stream_window), and [`resize_window`](Self::resize_window) and
    /// [`locked`](Self::locked) work.
    pub fn is_hyprland(&self) -> bool {
        self.hyprland.is_some()
    }

    /// Whether the screen is locked. `None` where the compositor does not tell.
    pub fn locked(&self) -> Option<Result<bool, Error>> {
        let h = self.hyprland.as_ref()?;
        Some(h.socket().and_then(|s| s.locked()))
    }

    /// Enabled outputs, primary first, then left to right. Hyprland knows no primary one; there
    /// it is the leftmost.
    pub fn outputs(&self) -> Vec<Output> {
        self.shared.lock().outputs()
    }

    /// Open windows, front to back, without panels and other things a taskbar leaves out.
    pub fn windows(&self) -> Result<Vec<Window>, Error> {
        if let Some(h) = &self.hyprland {
            let mut clients = h.socket()?.clients()?;
            clients.sort_by_key(hyprland::Client::depth);
            let state = self.shared.lock();
            let outputs = state.outputs();
            return Ok(clients
                .iter()
                .filter_map(|c| state.describe_client(c, &outputs))
                .collect());
        }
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
        if let Some(h) = &self.hyprland {
            if !self.shared.lock().is_open(id) {
                return None;
            }
            let clients = h.socket().and_then(|s| s.clients()).ok()?;
            let client = clients.iter().find(|c| c.id() == Some(id))?;
            let state = self.shared.lock();
            return state.describe_client(client, &state.outputs());
        }
        let state = self.shared.lock();
        let outputs = state.outputs();
        state
            .windows
            .values()
            .find(|w| w.ready && window_id(&w.uuid) == id)
            .and_then(|w| w.describe(&outputs))
    }

    /// Whether a window is still there, even if nothing else can be told of it right now.
    pub fn is_open(&self, id: u64) -> bool {
        if self.hyprland.is_some() {
            return self.shared.lock().is_open(id);
        }
        self.window(id).is_some()
    }

    /// Whether a window has the focus. `false` when that is not known.
    pub fn is_active(&self, id: u64) -> bool {
        match &self.hyprland {
            Some(h) => h.socket().and_then(|s| s.active()).ok().flatten() == Some(id),
            None => self.window(id).is_some_and(|w| w.active),
        }
    }

    /// Restores a window if minimised and makes it the active one. Does nothing when it already
    /// is, so an open menu survives.
    pub fn focus_window(&self, id: u64) -> Result<(), Error> {
        if let Some(h) = &self.hyprland {
            return h.socket()?.focus(id);
        }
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

    /// Resizes a window to `width` x `height` pixels. Only on Hyprland, where a tiled window
    /// takes what its neighbours can give.
    pub fn resize_window(&self, id: u64, width: u32, height: u32) -> Result<(), Error> {
        let h = self
            .hyprland
            .as_ref()
            .ok_or(Error::Missing("a way to resize windows"))?;
        let socket = h.socket()?;
        // By the size it has in both units, so that it is measured as its bounds were.
        let clients = socket.clients()?;
        let (Some(client), Some(window)) =
            (clients.iter().find(|c| c.id() == Some(id)), self.window(id))
        else {
            return Err(Error::NotFound(format!("window {id:#x}")));
        };
        let logical = |pixels: u32, frame: u32, bounds: u32| {
            (f64::from(pixels) * f64::from(frame) / f64::from(bounds.max(1))).round() as u32
        };
        let frame = client.frame();
        socket.resize(
            id,
            logical(width, frame.width, window.bounds.width),
            logical(height, frame.height, window.bounds.height),
        )
    }

    /// Turns on every display that is asleep. Returns whether any was.
    pub fn wake_displays(&self) -> bool {
        let mut woke = false;
        for o in self.shared.lock().outputs.values() {
            if let (Some(power), Some(false)) = (&o.power, o.powered) {
                power.on();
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
        stream.node = stream.status.node.wait()?;
        Ok(stream)
    }

    /// A virtual input device. Each caller gets its own, so the keys it holds are its own.
    pub fn fake_input(self: &Arc<Self>) -> Result<FakeInput, Error> {
        self.keep_input_present()?;
        let device = if self.hyprland.is_some() {
            Device::Virtual {
                pointer: self.virtual_pointer()?,
                keys: Box::new(self.keys()?),
                text: None,
                typed: false,
            }
        } else {
            Device::Kwin(self.input_device()?)
        };
        self.flush()?;
        Ok(FakeInput {
            device: Some(device),
            desktop: self.clone(),
        })
    }

    /// Plugs in a virtual input device that stays for as long as this connection does.
    ///
    /// Without a mouse of its own (a server, a laptop used by touch) a computer has no pointer
    /// as far as applications can tell. They ask for one when a device appears, and miss what
    /// it does until then, so the device must be there before the first click.
    pub fn keep_input_present(&self) -> Result<(), Error> {
        if self.presence.get().is_none() {
            let _ = self.presence.set(if self.hyprland.is_some() {
                Presence::Virtual(self.virtual_pointer()?, self.virtual_keyboard()?)
            } else {
                Presence::Kwin(self.input_device()?)
            });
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

    fn virtual_pointer(&self) -> Result<VirtualPointer, Error> {
        self.hyprland
            .as_ref()
            .and_then(|h| h.pointers.as_ref())
            .map(|m| VirtualPointer(m.create_virtual_pointer(self.seat.as_ref(), &self.qh, ())))
            .ok_or(Error::Missing("zwlr_virtual_pointer_manager_v1"))
    }

    fn virtual_keyboard(&self) -> Result<Keyboard, Error> {
        self.hyprland
            .as_ref()
            .and_then(|h| h.keyboards.as_ref())
            .zip(self.seat.as_ref())
            .map(|(m, seat)| Keyboard(m.create_virtual_keyboard(seat, &self.qh, ())))
            .ok_or(Error::Missing("zwp_virtual_keyboard_manager_v1"))
    }

    /// A virtual keyboard with the computer's layout.
    fn keys(&self) -> Result<Keys, Error> {
        let h = self
            .hyprland
            .as_ref()
            .ok_or(Error::Missing("zwp_virtual_keyboard_manager_v1"))?;
        let seat = self.seat.as_ref().ok_or(Error::Missing("wl_seat"))?;
        for _ in 0..5 {
            // Hyprland gives a new keyboard the configured layout and makes it the current one,
            // whose keymap every program is sent; so we ask for that as a program would.
            let keyboard = self.virtual_keyboard()?;
            let answer = Arc::new(Answer::default());
            let listener = seat.get_keyboard(&self.qh, answer.clone());
            self.flush()?;
            let keymap = answer.wait();
            if listener.version() >= 3 {
                listener.release();
            }
            // `None` when another session was typing text at that moment.
            if let Some(keymap) = keymap? {
                let start = h.socket().map(|s| s.keyboard()).unwrap_or_default();
                return Keys::new(keyboard, &keymap, start);
            }
        }
        Err(Error::Refused("the keyboard layout is not known".into()))
    }
}

/// How long to wait for a compositor that is too busy to read what we send.
const FLUSH_PATIENCE: Duration = Duration::from_secs(5);

/// Sends what is queued. A full socket only means that the compositor is busy, during a mode
/// change say, and what did not fit stays queued.
pub(crate) fn flush(conn: &Connection) -> Result<(), Error> {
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
    fn is_open(&self, id: u64) -> bool {
        self.toplevels.iter().any(|(_, known)| *known == Some(id))
    }

    /// `None` for what is not a window to a taskbar, such as an X11 menu.
    fn describe_client(&self, client: &hyprland::Client, outputs: &[Output]) -> Option<Window> {
        let id = client.id().filter(|id| self.is_open(*id))?;
        Some(Window {
            id,
            uuid: String::new(),
            title: client.title.clone(),
            app_id: client.class.clone(),
            pid: u32::try_from(client.pid).unwrap_or(0),
            bounds: layout::to_pixels(outputs, client.frame()),
            minimized: client.hidden,
            active: client.active(),
        })
    }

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

/// Something the compositor tells in answer to a request.
#[derive(Debug)]
pub(crate) struct Answer<T> {
    /// `None` until it answers.
    result: Mutex<Option<Result<T, String>>>,
    answered: Condvar,
}

impl<T> Default for Answer<T> {
    fn default() -> Self {
        Self {
            result: Mutex::new(None),
            answered: Condvar::new(),
        }
    }
}

impl<T> Answer<T> {
    fn give(&self, result: Result<T, String>) {
        *self.result.lock().expect("answer poisoned") = Some(result);
        self.answered.notify_all();
    }

    fn wait(&self) -> Result<T, Error> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut result = self.result.lock().expect("answer poisoned");
        loop {
            if let Some(result) = result.take() {
                return result.map_err(Error::Refused);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Timeout);
            }
            result = self
                .answered
                .wait_timeout(result, left)
                .expect("answer poisoned")
                .0;
        }
    }
}

/// How a stream request went.
#[derive(Debug, Default)]
pub(crate) struct StreamStatus {
    node: Answer<u32>,
    closed: AtomicBool,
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
    /// Until it is dropped.
    device: Option<Device>,
    desktop: Arc<Desktop>,
}

#[derive(Debug)]
enum Device {
    Kwin(OrgKdeKwinFakeInput),
    Virtual {
        pointer: VirtualPointer,
        // Boxed: it is much bigger than KWin's.
        keys: Box<Keys>,
        /// Made for the first text.
        text: Option<TextKeys>,
        /// Text was typed since the last key.
        typed: bool,
    },
}

impl FakeInput {
    fn device(&mut self) -> &mut Device {
        self.device.as_mut().expect("there until dropped")
    }

    /// Moves the pointer to a virtual desktop pixel.
    pub fn move_to(&mut self, x: i32, y: i32) -> Result<(), Error> {
        let outputs = self.desktop.outputs();
        if let Some((x, y)) = layout::to_logical(&outputs, x, y) {
            match self.device() {
                Device::Kwin(proxy) => proxy.pointer_motion_absolute(x, y),
                Device::Virtual { pointer, .. } => pointer.move_to(&outputs, x, y),
            }
        }
        self.desktop.flush()
    }

    /// `button` is an evdev code (`BTN_LEFT` is 0x110).
    pub fn button(&mut self, button: u32, pressed: bool) -> Result<(), Error> {
        match self.device() {
            Device::Kwin(proxy) => proxy.button(button, u32::from(pressed)),
            Device::Virtual { pointer, .. } => pointer.button(button, pressed),
        }
        self.desktop.flush()
    }

    /// Scrolls, in the compositor's units (15 to a wheel notch); positive is down or right.
    pub fn scroll(&mut self, horizontal: bool, amount: f64) -> Result<(), Error> {
        match self.device() {
            Device::Kwin(proxy) => proxy.axis(u32::from(horizontal), amount),
            Device::Virtual { pointer, .. } => pointer.scroll(horizontal, amount),
        }
        self.desktop.flush()
    }

    /// `key` is an evdev code (`KEY_ESC` is 1).
    pub fn key(&mut self, key: u32, pressed: bool) -> Result<(), Error> {
        match self.device() {
            Device::Kwin(proxy) => proxy.keyboard_key(key, u32::from(pressed)),
            Device::Virtual { keys, .. } => keys.key(key, pressed),
        }
        self.desktop.flush()
    }

    /// Whether [`keysym`](Self::keysym) works (not before Plasma 6.5).
    pub fn has_keysym(&mut self) -> bool {
        match self.device() {
            Device::Kwin(proxy) => proxy.version() >= 6,
            Device::Virtual { .. } => true,
        }
    }

    /// Says what [`keysym`](Self::keysym) will be asked for next, up to
    /// [`KEYSYMS_AT_ONCE`](Self::KEYSYMS_AT_ONCE) of them. Returns whether programs need a moment
    /// before that, to follow a change of the keymap.
    pub fn prepare_keysyms(&mut self, keysyms: &[u32]) -> Result<bool, Error> {
        let desktop = self.desktop.clone();
        let Device::Virtual { text, typed, .. } = self.device() else {
            return Ok(false);
        };
        *typed = true;
        let text = match text {
            Some(text) => text,
            none => none.insert(TextKeys::new(desktop.virtual_keyboard()?)),
        };
        let settle = text.prepare(keysyms)?;
        desktop.flush()?;
        Ok(settle)
    }

    /// Gets ready for [`key`](Self::key) after text was typed. Returns whether programs need a
    /// moment before that, to follow the change of the keymap.
    pub fn prepare_keys(&mut self) -> Result<bool, Error> {
        let Device::Virtual { keys, typed, .. } = self.device() else {
            return Ok(false);
        };
        if !std::mem::take(typed) {
            return Ok(false);
        }
        keys.resume();
        self.desktop.flush()?;
        Ok(true)
    }

    /// How many keysyms one keymap has room for.
    pub const KEYSYMS_AT_ONCE: usize = virtual_input::TEXT_KEY_COUNT;

    /// Presses or releases whatever types `keysym`, in the keyboard layout or not.
    pub fn keysym(&mut self, keysym: u32, pressed: bool) -> Result<(), Error> {
        match self.device() {
            Device::Kwin(proxy) => proxy.keyboard_keysym(keysym, u32::from(pressed)),
            Device::Virtual { text, .. } => {
                if let Some(text) = text {
                    text.keysym(keysym, pressed);
                }
            }
        }
        self.desktop.flush()
    }
}

impl Drop for FakeInput {
    fn drop(&mut self) {
        match self.device.take() {
            Some(Device::Kwin(proxy)) if proxy.version() >= 5 => proxy.destroy(),
            // The virtual ones unplug themselves, before the flush.
            device => drop(device),
        }
        let _ = self.desktop.flush();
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
        let kwin = |m: &OrgKdeKwinDpmsManager| Power::Kwin(m.get(&output, qh, name));
        let wlr = |m: &ZwlrOutputPowerManagerV1| Power::Wlr(m.get_output_power(&output, qh, name));
        let power = self
            .dpms
            .as_ref()
            .map(kwin)
            .or_else(|| self.power.as_ref().map(wlr));
        self.shared.lock().outputs.insert(
            name,
            OutputEntry {
                output,
                xdg,
                power,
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
                    if let Some(power) = gone.power {
                        power.release();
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

impl Dispatch<ZwlrOutputPowerV1, u32> for Events {
    fn event(
        events: &mut Self,
        _: &ZwlrOutputPowerV1,
        event: zwlr_output_power_v1::Event,
        &id: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        events.output(id, |o| match event {
            zwlr_output_power_v1::Event::Mode {
                mode: WEnum::Value(mode),
            } => o.powered = Some(mode == zwlr_output_power_v1::Mode::On),
            // The switch works no more.
            zwlr_output_power_v1::Event::Failed => {
                if let Some(power) = o.power.take() {
                    power.release();
                }
            }
            _ => {}
        });
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for Events {
    fn event(
        events: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            events.shared.lock().toplevels.push((toplevel, None));
        }
    }

    event_created_child!(Events, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for Events {
    fn event(
        events: &mut Self,
        window: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut state = events.shared.lock();
        match event {
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                if let Some(known) = state.toplevels.iter_mut().find(|(w, _)| w == window) {
                    known.1 = hyprland::window_id(&identifier);
                }
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                state.toplevels.retain(|(w, _)| w != window);
                window.destroy();
            }
            _ => {}
        }
    }
}

/// Listens for the keymap alone: `None` when it is one of our own.
impl Dispatch<wl_keyboard::WlKeyboard, Arc<Answer<Option<String>>>> for Events {
    fn event(
        _: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        answer: &Arc<Answer<Option<String>>>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { fd, size, .. } = event {
            let fd: OwnedFd = fd;
            answer.give(Ok(virtual_input::read_keymap(fd, size)));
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
            Event::Created { node } => status.node.give(Ok(node)),
            Event::Failed { error } => status.node.give(Err(error)),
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
delegate_noop!(Events: ZwlrOutputPowerManagerV1);
delegate_noop!(Events: ZwlrVirtualPointerManagerV1);
delegate_noop!(Events: ZwlrVirtualPointerV1);
delegate_noop!(Events: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Events: ZwpVirtualKeyboardV1);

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
